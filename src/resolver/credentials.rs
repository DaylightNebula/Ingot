use std::{collections::BTreeMap, env, path::Path, process::Stdio, time::{SystemTime, UNIX_EPOCH}};

use anyhow::Context;
use reqwest::header::HeaderValue;
use serde::{Deserialize, Serialize};
use tokio::{io::{AsyncBufReadExt, AsyncWriteExt, BufReader}, process::Command};

/// Start of the names of providers that are part of cargo.
const BUILT_IN: &str = "cargo:";

/// Provider for tokens in the environment and in the files of cargo, the default.
const STORED: &str = "cargo:token";

/// Program of macOS that reads the keychain.
const KEYCHAIN_PROGRAM: &str = "/usr/bin/security";

/// Exit code of `KEYCHAIN_PROGRAM` if there is no such entry.
const KEYCHAIN_NOT_FOUND: i32 = 44;

/// Version of cargo's protocol for providers.
const PROTOCOL: u32 = 1;

/// How long a token has to be valid for to be used again, in seconds.
const EXPIRATION_MARGIN: u64 = 30;

/// The program and arguments of a provider, or the name of one.
pub type Provider = Vec<String>;

/// A provider in a config file.
///
/// Variants:
/// * Text: Program and arguments, separated by spaces.
/// * List: The same as a list.
#[derive(Clone, Deserialize)]
#[serde(untagged)]
pub enum ProviderConfig {
    Text(String),
    List(Vec<String>)
}

/// Settings of cargo that are the same for every registry.
///
/// Fields:
/// * providers: Providers to ask, starting with the last one.
/// * aliases: Providers that have a name.
#[derive(Default)]
pub struct CredentialConfig {
    pub providers: Vec<Provider>,
    pub aliases: BTreeMap<String, Provider>
}

/// The registry that a token is needed for.  Has no `Debug`, so the token is never shown.
///
/// Fields:
/// * index_url: Url of its index, like cargo writes it.
/// * name: Name in the config files, if there is one.
/// * headers: Headers of the response that asked for a token.
/// * stored: Token from the environment or a file of cargo.
pub struct TokenRequest<'a> {
    pub index_url: &'a str,
    pub name: Option<&'a str>,
    pub headers: &'a [String],
    pub stored: Option<String>
}

/// A token and how long it can be used.  Has no `Debug`, so it is never shown.
///
/// Fields:
/// * value: Content of the `Authorization` header.
/// * lifetime: When it has to be replaced.
/// * is_used: Whether it was part of a request already.
#[derive(Clone)]
pub struct Token {
    pub value: HeaderValue,
    lifetime: Lifetime,
    pub is_used: bool
}

/// How long a token can be used.
///
/// Variants:
/// * Session: Until ingot ends.
/// * Once: For a single request.
/// * Until: Until a time in seconds since 1970.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lifetime {
    Session,
    Once,
    Until(u64)
}

/// Answer of a provider that did not fail.
///
/// Variants:
/// * Found: The token.
/// * Missing: Why the next provider has to be asked.
enum Answer {
    Found(Token),
    Missing(String)
}

/// First message of an external provider.
///
/// Fields:
/// * v: Supported versions of the protocol.
#[derive(Deserialize)]
struct Hello {
    v: Vec<u32>
}

/// Request for an external provider.
///
/// Fields:
/// * v: Version of the protocol.
/// * registry: Registry that needs a token.
/// * kind: What to do, always `get`.
/// * operation: What the token is for, always `read`.
/// * args: Arguments from the config.
#[derive(Serialize)]
struct Request<'a> {
    v: u32,
    registry: RequestRegistry<'a>,
    kind: &'a str,
    operation: &'a str,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    args: &'a [String]
}

/// Registry in a `Request`, see `TokenRequest` for the fields.
#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
struct RequestRegistry<'a> {
    index_url: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    headers: &'a [String]
}

/// Response of an external provider.  Has no `Debug`, so the token is never shown.
///
/// Variants:
/// * Ok: The token, `cache` is `session`, `never` or `expires`.  The last one has an `expiration`.
/// * Err: What went wrong, `message` and `caused_by` are only used for some kinds.
#[derive(Deserialize)]
enum Response {
    Ok {
        token: String,
        #[serde(default)]
        cache: String,
        #[serde(default)]
        expiration: Option<u64>
    },
    Err {
        kind: String,
        #[serde(default)]
        message: String,
        #[serde(default, rename = "caused-by")]
        caused_by: Vec<String>
    }
}

impl ProviderConfig {
    /// Splits the provider into its program and arguments.
    ///
    /// # Parameters
    /// * base: Folder that the path of the program starts at, names without a slash are not changed.
    pub fn into_provider(self, base: &Path) -> Provider {
        let mut words = match self {
            Self::Text(text) => text.split_whitespace().map(str::to_string).collect::<Vec<_>>(),
            Self::List(words) => words
        };
        if let Some(program) = words.first_mut() && !program.starts_with(BUILT_IN) && program.contains(['/', '\\']) {
            *program = base.join(&*program).display().to_string();
        }
        words
    }
}

impl Token {
    /// Checks a token and creates one that can be used as long as `lifetime` says.
    fn new(value: &str, lifetime: Lifetime) -> anyhow::Result<Self> {
        // the error does not contain the token
        anyhow::ensure!(!value.trim().is_empty(), "The token is empty");
        let mut value = HeaderValue::from_str(value.trim()).context("The token has invalid characters")?;
        value.set_sensitive(true);
        Ok(Self { value, lifetime, is_used: false })
    }

    /// Checks if the token can be used for the next request.
    pub fn is_usable(&self) -> bool {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |time| time.as_secs());
        !self.is_used || match self.lifetime {
            Lifetime::Session => true,
            Lifetime::Once => false,
            Lifetime::Until(end) => now + EXPIRATION_MARGIN < end
        }
    }
}

impl CredentialConfig {
    /// Asks the providers of a registry for its token.
    ///
    /// Like in cargo the last provider is asked first, and the others only if it does not know the
    /// registry.
    ///
    /// # Parameters
    /// * provider: Provider of this registry, it replaces the ones for every registry.
    /// * request: Registry that needs a token.
    ///
    /// # Errors
    /// * A provider fails, or its token is not valid.
    /// * No provider has a token.
    pub async fn find_token(&self, provider: Option<&Provider>, request: &TokenRequest<'_>) -> anyhow::Result<Token> {
        let default = [vec![STORED.to_string()]];
        let providers = match provider {
            Some(provider) => std::slice::from_ref(provider),
            None if self.providers.is_empty() => &default,
            None => &self.providers
        };

        // an alias cannot replace one of the built-in names
        let mut reasons = Vec::new();
        let mut uses_stored = false;
        for provider in providers.iter().rev() {
            let name = provider.first().map(String::as_str).unwrap_or_default();
            let alias = self.alias(name);
            let provider = alias.as_ref().unwrap_or(provider);
            let (program, args) = provider.split_first().context("A credential provider has no name")?;
            uses_stored |= program == STORED;
            let answer = ask_provider(program, args, request)
                .await
                .with_context(|| format!("Credential provider {name:?} failed"))?;
            match answer {
                Answer::Found(token) => return Ok(token),
                Answer::Missing(reason) => reasons.push(format!("{name:?} {reason}"))
            }
        }

        // explain what to do, depending on what was tried
        let reasons = reasons.join(", ");
        match request.name {
            Some(name) if uses_stored => anyhow::bail!(
                "Registry {name:?} needs a token, run `cargo login --registry {name}` or set {} ({reasons})",
                variable_name(name, "TOKEN")
            ),
            Some(name) => anyhow::bail!(
                "Registry {name:?} needs a token, but its credential provider has none ({reasons}).  \
                `cargo login --registry {name}` may add it"
            ),
            None => anyhow::bail!(
                "Registry {:?} needs a token, add it to `.cargo/config.toml` to give it a name ({reasons})",
                request.index_url
            )
        }
    }

    /// Finds the provider an alias stands for, variables replace the config files.
    fn alias(&self, name: &str) -> Option<Provider> {
        if name.starts_with(BUILT_IN) || name.contains(['/', '\\']) { return None }
        let variable = format!("CARGO_CREDENTIAL_ALIAS_{}", name.to_uppercase().replace('-', "_"));
        provider_variable(&variable).or_else(|| self.aliases.get(name).cloned())
    }
}

/// Gets the name of the variable for a setting of a registry.
///
/// # Parameters
/// * name: Name of the registry.
/// * setting: Name of the setting in uppercase.
pub fn variable_name(name: &str, setting: &str) -> String {
    format!("CARGO_REGISTRIES_{}_{setting}", name.to_uppercase().replace('-', "_"))
}

/// Reads a provider from an environment variable, `None` if it is empty or not set.
///
/// # Parameters
/// * variable: Name of the variable.
pub fn provider_variable(variable: &str) -> Option<Provider> {
    let provider = ProviderConfig::Text(env::var(variable).ok()?).into_provider(Path::new(""));
    Some(provider).filter(|provider| !provider.is_empty())
}

/// Asks a single provider for a token.
async fn ask_provider(program: &str, args: &[String], request: &TokenRequest<'_>) -> anyhow::Result<Answer> {
    // these need a library of their system
    let system = |name: &str, is_current: bool| Ok(Answer::Missing(match is_current {
        true => "is not supported by ingot, use \"cargo:token\" or \"cargo:token-from-stdout\"".to_string(),
        false => format!("only works on {name}")
    }));
    match program {
        STORED => match &request.stored {
            Some(token) => Ok(Answer::Found(Token::new(token, Lifetime::Session)?)),
            None => Ok(Answer::Missing("has no token for it".to_string()))
        },
        "cargo:token-from-stdout" => run_command(args, request).await,
        "cargo:macos-keychain" if cfg!(target_os = "macos") => read_keychain(KEYCHAIN_PROGRAM, request).await,
        "cargo:macos-keychain" => system("macOS", false),
        "cargo:wincred" => system("Windows", cfg!(windows)),
        "cargo:libsecret" => system("Linux", cfg!(target_os = "linux")),
        _ if program.starts_with(BUILT_IN) => anyhow::bail!("There is no built-in credential provider with this name"),
        _ => run_external(program, args, request).await
    }
}

/// Runs a command that prints a token.
async fn run_command(args: &[String], request: &TokenRequest<'_>) -> anyhow::Result<Answer> {
    let (program, args) = args
        .split_first()
        .context("It needs a command that prints a token, like \"cargo:token-from-stdout my-command\"")?;
    let mut command = Command::new(program);
    command
        .args(args)
        .env("CARGO_REGISTRY_INDEX_URL", request.index_url)
        .stderr(Stdio::inherit())
        .stdin(Stdio::inherit())
        .kill_on_drop(true);
    if let Some(name) = request.name { command.env("CARGO_REGISTRY_NAME_OPT", name); }
    let output = command
        .output()
        .await
        .with_context(|| format!("Failed to start {program:?}"))?;
    anyhow::ensure!(output.status.success(), "{program:?} failed with {}", output.status);
    read_token(output.stdout).with_context(|| format!("Failed to use the output of {program:?}"))
}

/// Reads the token that cargo saved to the keychain of macOS.
async fn read_keychain(program: &str, request: &TokenRequest<'_>) -> anyhow::Result<Answer> {
    let output = Command::new(program)
        .args(["find-generic-password", "-w", "-s", &format!("cargo-registry:{}", request.index_url)])
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .with_context(|| format!("Failed to start {program:?}"))?;
    if output.status.code() == Some(KEYCHAIN_NOT_FOUND) {
        return Ok(Answer::Missing("has no token for it".to_string()))
    }
    anyhow::ensure!(
        output.status.success(),
        "Failed to read the keychain: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    read_token(output.stdout).context("Failed to use the entry in the keychain")
}

/// Reads a token that a program printed.  Errors never contain the output.
fn read_token(output: Vec<u8>) -> anyhow::Result<Answer> {
    let output = String::from_utf8(output)
        .ok()
        .context("The token is not valid UTF-8")?;
    anyhow::ensure!(output.trim().lines().count() < 2, "Expected a single token, but there is more than one line");
    Ok(Answer::Found(Token::new(&output, Lifetime::Session)?))
}

/// Asks an external provider with the protocol of cargo.
async fn run_external(program: &str, args: &[String], request: &TokenRequest<'_>) -> anyhow::Result<Answer> {
    let mut child = Command::new(program)
        .arg("--cargo-plugin")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("Failed to start {program:?}, is it installed?"))?;
    let mut input = child.stdin.take().context("The provider has no input")?;
    let output = child.stdout.take().context("The provider has no output")?;
    let mut lines = BufReader::new(output).lines();

    // the provider says first which versions it supports
    let missing = "The provider ended without an answer";
    let hello = lines.next_line().await?.context(missing)?;
    let hello = serde_json::from_str::<Hello>(&hello)
        .ok()
        .context("The first message of the provider is not valid")?;
    anyhow::ensure!(hello.v.contains(&PROTOCOL), "The provider only supports the protocol versions {:?}", hello.v);

    // send a single request
    let TokenRequest { index_url, name, headers, .. } = request;
    let registry = RequestRegistry { index_url, name: *name, headers };
    let message = Request { v: PROTOCOL, registry, kind: "get", operation: "read", args };
    let mut message = serde_json::to_vec(&message).context("Failed to create the request")?;
    message.push(b'\n');
    input.write_all(&message).await.context("Failed to send the request")?;
    input.flush().await.context("Failed to send the request")?;

    // errors of serde could show the token
    let response = lines.next_line().await?.context(missing)?;
    let response = serde_json::from_str::<Response>(&response)
        .ok()
        .context("The response of the provider is not valid")?;
    drop(input);
    child.wait().await.context("Failed to wait for the provider")?;

    match response {
        Response::Ok { token, cache, expiration } => {
            let lifetime = match (cache.as_str(), expiration) {
                ("session", _) => Lifetime::Session,
                ("expires", Some(end)) => Lifetime::Until(end),
                _ => Lifetime::Once
            };
            Ok(Answer::Found(Token::new(&token, lifetime)?))
        },
        Response::Err { kind, message, caused_by } => match kind.as_str() {
            "not-found" => Ok(Answer::Missing("has no token for it".to_string())),
            "url-not-supported" => Ok(Answer::Missing("does not support it".to_string())),
            "operation-not-supported" => anyhow::bail!("It cannot be used to read from a registry"),
            _ => {
                let causes = [message]
                    .into_iter()
                    .chain(caused_by)
                    .filter(|text| !text.is_empty())
                    .collect::<Vec<_>>();
                anyhow::bail!(if causes.is_empty() { format!("Unknown error {kind:?}") } else { causes.join(": ") })
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf};

    use super::*;
    use crate::resolver::test_packages::{message, test_folder};

    /// Writes a shell script.
    fn write_script(folder: &Path, name: &str, code: &str) -> anyhow::Result<PathBuf> {
        let file = folder.join(name);
        fs::write(&file, format!("#!/bin/sh\n{code}\n"))?;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755))?;
        Ok(file)
    }

    /// Creates a request for the registry `my`.
    fn request(stored: Option<&str>) -> TokenRequest<'static> {
        TokenRequest {
            index_url: "sparse+https://example.com/",
            name: Some("my"),
            headers: &[],
            stored: stored.map(str::to_string)
        }
    }

    /// Splits a provider like it is in a config file.
    fn provider(text: &str) -> Provider { ProviderConfig::Text(text.to_string()).into_provider(Path::new("/base")) }

    /// Gets the token that an answer has.
    fn found(answer: Answer) -> Option<String> {
        match answer {
            Answer::Found(token) => Some(token.value.to_str().ok()?.to_string()),
            Answer::Missing(_) => None
        }
    }

    #[test]
    fn only_paths_of_programs_start_at_the_config() {
        assert_eq!(provider("bin/get --account me"), ["/base/bin/get", "--account", "me"]);
        assert_eq!(provider("/bin/get"), ["/bin/get"]);
        assert_eq!(provider("get a/b"), ["get", "a/b"]);
        assert_eq!(provider("cargo:token-from-stdout a/b"), ["cargo:token-from-stdout", "a/b"]);
    }

    #[test]
    fn tokens_are_used_as_long_as_the_provider_allows() -> anyhow::Result<()> {
        for (lifetime, expected) in [
            (Lifetime::Session, true),
            (Lifetime::Once, false),
            (Lifetime::Until(2), false),
            (Lifetime::Until(u64::MAX), true)
        ] {
            let mut token = Token::new("value", lifetime)?;
            assert!(token.is_usable());
            token.is_used = true;
            assert_eq!(token.is_usable(), expected, "{lifetime:?}");
            assert!(!format!("{:?}", token.value).contains("value"));
        }
        assert!(Token::new(" \n", Lifetime::Session).is_err());
        let error = message(Token::new("a\nsecret", Lifetime::Session).map(|_| ()));
        assert!(error.contains("invalid characters") && !error.contains("secret"), "{error}");
        Ok(())
    }

    #[tokio::test]
    async fn the_last_provider_is_asked_first() -> anyhow::Result<()> {
        let mut config = CredentialConfig {
            providers: [STORED, "cargo:token-from-stdout echo printed"].map(provider).to_vec(),
            ..Default::default()
        };
        let value = |token: Token| token.value.to_str().map(str::to_string);
        assert_eq!(value(config.find_token(None, &request(Some("stored"))).await?)?, "printed");
        assert_eq!(value(config.find_token(Some(&provider(STORED)), &request(Some("stored"))).await?)?, "stored");

        // providers of other systems are skipped, and named if there is no token at all
        config.providers = [STORED, "cargo:wincred", "cargo:libsecret"].map(provider).to_vec();
        assert_eq!(value(config.find_token(None, &request(Some("stored"))).await?)?, "stored");
        let error = message(config.find_token(None, &request(None)).await.map(|_| ()));
        for part in ["cargo login --registry my", "CARGO_REGISTRIES_MY_TOKEN", "\"cargo:wincred\"", "\"cargo:libsecret\""] {
            assert!(error.contains(part), "{error}");
        }

        // an alias can have arguments, but cannot replace a built-in provider
        config.aliases = BTreeMap::from([
            ("mine".to_string(), provider("cargo:token-from-stdout echo alias")),
            (STORED.to_string(), provider("cargo:token-from-stdout echo wrong"))
        ]);
        assert_eq!(value(config.find_token(Some(&provider("mine")), &request(None)).await?)?, "alias");
        assert_eq!(value(config.find_token(Some(&provider(STORED)), &request(Some("stored"))).await?)?, "stored");
        for (name, expected) in [
            ("cargo:unknown", "no built-in credential provider"),
            ("cargo:token-from-stdout", "needs a command"),
            ("cargo:token-from-stdout false", "failed with"),
            ("/missing/program", "is it installed")
        ] {
            let error = message(config.find_token(Some(&provider(name)), &request(None)).await.map(|_| ()));
            assert!(error.contains(expected), "{error}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn the_keychain_is_read_with_the_name_cargo_uses() -> anyhow::Result<()> {
        // a fake program, so the keychain of the user is never read
        let folder = test_folder("keychain")?;
        let log = folder.join("log");
        let script = |code: &str| write_script(&folder, "security", &format!("echo \"$@\" > {log:?}\n{code}"));
        let program = script("echo secret")?.display().to_string();
        let answer = read_keychain(&program, &request(None)).await?;
        assert_eq!(found(answer).as_deref(), Some("secret"));
        assert_eq!(
            fs::read_to_string(&log)?.trim(),
            "find-generic-password -w -s cargo-registry:sparse+https://example.com/"
        );

        script("exit 44")?;
        assert_eq!(found(read_keychain(&program, &request(None)).await?), None);
        script("echo locked >&2; exit 51")?;
        let error = message(read_keychain(&program, &request(None)).await.map(|_| ()));
        assert!(error.contains("locked"), "{error}");

        fs::remove_dir_all(&folder)?;
        Ok(())
    }

    #[tokio::test]
    async fn responses_of_external_providers_never_show_a_token() -> anyhow::Result<()> {
        let folder = test_folder("credential-responses")?;
        for (hello, response, expected) in [
            ("{\"v\":[1]}", "{\"Ok\":{\"kind\":\"get\",\"token\":7,\"x\":\"secret\"}}", "response of the provider is not valid"),
            ("secret", "", "first message"),
            ("{\"v\":[2]}", "", "versions [2]"),
            ("{\"v\":[1]}", "", "ended without an answer"),
            ("{\"v\":[1]}", "{\"Err\":{\"kind\":\"operation-not-supported\"}}", "cannot be used to read"),
            ("{\"v\":[1]}", "{\"Err\":{\"kind\":\"new\"}}", "Unknown error \"new\""),
            ("{\"v\":[1]}", "{\"Err\":{\"kind\":\"other\",\"message\":\"a\",\"caused-by\":[\"b\"]}}", "a: b")
        ] {
            let print = if response.is_empty() { String::new() } else { format!("echo '{response}'") };
            let script = write_script(&folder, "provider", &format!("echo '{hello}'\nread line\n{print}"))?;
            let error = message(run_external(&script.display().to_string(), &[], &request(None)).await.map(|_| ()));
            assert!(error.contains(expected) && !error.contains("secret"), "{error}");
        }
        fs::remove_dir_all(&folder)?;
        Ok(())
    }
}
