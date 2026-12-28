use std::{
    fs, io::{BufRead, BufReader, Write}, net::{TcpListener, TcpStream}, path::{Path, PathBuf},
    process::{Command, Output}, sync::{Arc, Mutex}, thread
};

use anyhow::Context;
use flate2::{Compression, write::GzEncoder};
use sha2::{Digest, Sha256};

/// Folders of a test, deleted once it succeeds.
///
/// Fields:
/// * root: Folder that contains everything else, including the project in `app`.
pub struct Sandbox {
    pub root: PathBuf
}

/// A crate to publish.
///
/// Fields:
/// * name: Name of the crate.
/// * version: Version of the crate.
/// * deps: Name and range of its dependencies, from the same registry.
/// * code: Content of `src/lib.rs`.
pub struct TestCrate<'a> {
    pub name: &'a str,
    pub version: &'a str,
    pub deps: &'a [(&'a str, &'a str)],
    pub code: &'a str
}

/// A request that a server got.
///
/// Fields:
/// * path: Requested path.
/// * token: Content of the `Authorization` header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub path: String,
    pub token: Option<String>
}

/// A registry that is served from a folder.
///
/// Fields:
/// * folder: Folder with the `index` and the archives in `dl`.
/// * address: Url of the server.
/// * tokens: Tokens that are accepted, everybody has access if there are none.
/// * requests: Every request so far.
pub struct Registry {
    pub folder: PathBuf,
    pub address: String,
    pub tokens: Arc<Mutex<Vec<String>>>,
    requests: Arc<Mutex<Vec<Request>>>
}

impl Sandbox {
    /// Creates the empty folders of a test.
    pub fn new(name: &str) -> anyhow::Result<Self> {
        let root = std::env::temp_dir().join(format!("ingot-sources-{name}-{}", std::process::id()));
        if root.exists() { fs::remove_dir_all(&root)?; }
        fs::create_dir_all(root.join("cargo-home"))?;
        Ok(Self { root: fs::canonicalize(root)? })
    }

    /// Writes a file and creates its folder.
    pub fn write(&self, file: &str, content: &str) -> anyhow::Result<()> {
        let file = self.root.join(file);
        fs::create_dir_all(file.parent().context("File has no folder")?)?;
        fs::write(&file, content).with_context(|| format!("Failed to write {file:?}"))
    }

    /// Writes a library, `manifest` is everything after its version.
    pub fn write_lib(&self, folder: &str, name: &str, version: &str, manifest: &str, code: &str) -> anyhow::Result<()> {
        self.write(
            &format!("{folder}/Cargo.toml"),
            &format!("[package]\nname = {name:?}\nversion = {version:?}\nedition = \"2021\"\n{manifest}")
        )?;
        self.write(&format!("{folder}/src/lib.rs"), code)
    }

    /// Writes the project, `code` is what its program prints.
    pub fn write_app(&self, manifest: &str, code: &str) -> anyhow::Result<()> {
        self.write(
            "app/Cargo.toml",
            &format!("[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{manifest}")
        )?;
        self.write("app/src/main.rs", &format!("fn main() {{ println!(\"{{}}\", {code}); }}"))
    }

    /// Creates a command that runs ingot for the project in a folder, without any setting of the user.
    pub fn ingot(&self, folder: &str, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ingot"));
        for (name, _) in std::env::vars() {
            if name.starts_with("CARGO") || name.starts_with("INGOT") { command.env_remove(name); }
        }
        command
            .args(args)
            .current_dir(self.root.join(folder))
            .env("INGOT_HOME", self.root.join("ingot-home"))
            .env("CARGO_HOME", self.root.join("cargo-home"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0");
        command
    }

    /// Runs the project, returns what the program prints and the messages of ingot.
    pub fn run(&self) -> anyhow::Result<(String, String)> { finish(&mut self.ingot("app", &["run"])) }

    /// Runs the project, which has to fail.  Returns the messages of ingot.
    pub fn fail(&self) -> anyhow::Result<String> {
        let output = self.ingot("app", &["run"]).output()?;
        anyhow::ensure!(!output.status.success(), "It worked: {}", String::from_utf8_lossy(&output.stdout));
        Ok(String::from_utf8(output.stderr)?)
    }

    /// Reads the lock file of the project.
    pub fn lock(&self) -> anyhow::Result<String> {
        fs::read_to_string(self.root.join("app/target/ingot.lock")).context("Failed to read the lock file")
    }

    /// Deletes everything.
    pub fn delete(self) -> anyhow::Result<()> { Ok(fs::remove_dir_all(&self.root)?) }
}

impl Registry {
    /// Starts an empty registry that saves its files to a folder of a test.
    pub fn start(sandbox: &Sandbox, name: &str) -> anyhow::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let registry = Self {
            folder: sandbox.root.join(name),
            address: format!("http://{}", listener.local_addr()?),
            tokens: Arc::default(),
            requests: Arc::default()
        };
        fs::create_dir_all(registry.folder.join("dl"))?;
        fs::create_dir_all(registry.folder.join("index"))?;
        registry.write_config("")?;

        let (folder, tokens, requests) = (registry.folder.clone(), registry.tokens.clone(), registry.requests.clone());
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = answer(stream, &folder, &tokens, &requests);
            }
        });
        Ok(registry)
    }

    /// Writes the config of the index, `keys` are added to the download url.
    pub fn write_config(&self, keys: &str) -> anyhow::Result<()> {
        let config = format!("{{\"dl\":\"{}/dl/{{crate}}-{{version}}.crate\"{keys}}}", self.address);
        Ok(fs::write(self.folder.join("index/config.json"), config)?)
    }

    /// Makes the registry private, so every request needs this token.
    pub fn require_token(&self, token: &str) -> anyhow::Result<()> {
        if let Ok(mut tokens) = self.tokens.lock() { *tokens = vec![token.to_string()]; }
        self.write_config(",\"auth-required\":true")
    }

    /// Gets the url of the index.
    pub fn index(&self) -> String { format!("sparse+{}/index/", self.address) }

    /// Adds a version of a crate.
    pub fn publish(&self, package: TestCrate) -> anyhow::Result<()> { publish(&self.folder, &package) }

    /// Takes every request since the last call.
    pub fn take_requests(&self) -> Vec<Request> {
        self.requests
            .lock()
            .map(|mut requests| std::mem::take(&mut *requests))
            .unwrap_or_default()
    }
}

/// Runs a command that has to work, returns its output and messages.
pub fn finish(command: &mut Command) -> anyhow::Result<(String, String)> {
    let Output { status, stdout, stderr } = command.output()?;
    let messages = String::from_utf8(stderr)?;
    anyhow::ensure!(status.success(), "{command:?} failed: {messages}");
    Ok((String::from_utf8(stdout)?.trim().to_string(), messages))
}

/// Runs git in a folder without the settings of the user, returns what it prints.
pub fn git(folder: &Path, args: &[&str]) -> anyhow::Result<String> {
    let mut command = Command::new("git");
    command
        .current_dir(folder)
        .args(["-c", "user.name=test", "-c", "user.email=test@localhost"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    Ok(finish(&mut command)?.0)
}

/// Adds a version of a crate to the `index` and `dl` in a folder.
pub fn publish(folder: &Path, package: &TestCrate) -> anyhow::Result<()> {
    let TestCrate { name, version, deps, code } = package;
    let archive = create_archive(package)?;
    fs::write(folder.join(format!("dl/{name}-{version}.crate")), &archive)?;

    // add a line to the index
    let deps = deps
        .iter()
        .map(|(name, range)| format!(
            r#"{{"name":{name:?},"req":{range:?},"features":[],"optional":false,"default_features":true,"target":null,"kind":"normal"}}"#
        ))
        .collect::<Vec<_>>()
        .join(",");
    let line = format!(
        "{{\"name\":{name:?},\"vers\":{version:?},\"deps\":[{deps}],\"cksum\":\"{}\",\"features\":{{}},\"yanked\":false}}\n",
        checksum(&archive)
    );
    anyhow::ensure!(!code.is_empty() && name.len() > 3, "Test crates need code and a longer name");
    let file = folder.join(format!("index/{}/{}/{name}", &name[..2], &name[2..4]));
    fs::create_dir_all(file.parent().context("File has no folder")?)?;
    let old = fs::read_to_string(&file).unwrap_or_default();
    Ok(fs::write(&file, old + &line)?)
}

/// Creates the `.crate` file of a crate.
fn create_archive(package: &TestCrate) -> anyhow::Result<Vec<u8>> {
    let TestCrate { name, version, deps, code } = package;
    let deps = deps
        .iter()
        .map(|(name, range)| format!("{name} = {range:?}\n"))
        .collect::<String>();
    let manifest = format!(
        "[package]\nname = {name:?}\nversion = {version:?}\nedition = \"2021\"\n[dependencies]\n{deps}"
    );

    let mut archive = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
    for (file, content) in [("Cargo.toml", manifest.as_str()), ("src/lib.rs", code)] {
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_mode(0o644);
        archive.append_data(&mut header, format!("{name}-{version}/{file}"), content.as_bytes())?;
    }
    Ok(archive.into_inner()?.finish()?)
}

/// Gets the SHA-256 of some bytes.
pub fn checksum(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Answers a single request with a file.
fn answer(
    mut stream: TcpStream,
    folder: &Path,
    tokens: &Mutex<Vec<String>>,
    requests: &Mutex<Vec<Request>>
) -> anyhow::Result<()> {
    let mut lines = BufReader::new(stream.try_clone()?).lines();
    let first = lines.next().context("Request is empty")??;
    let path = first.split(' ').nth(1).context("Request has no path")?.to_string();
    let mut token = None;
    for line in lines {
        let line = line?;
        if line.is_empty() { break }
        if let Some((name, value)) = line.split_once(": ") && name.eq_ignore_ascii_case("authorization") {
            token = Some(value.to_string());
        }
    }

    // a private registry refuses everything without its token
    let has_access = tokens
        .lock()
        .is_ok_and(|tokens| tokens.is_empty() || token.as_ref().is_some_and(|token| tokens.contains(token)));
    if let Ok(mut requests) = requests.lock() { requests.push(Request { path: path.clone(), token }); }
    let (status, body) = match fs::read(folder.join(path.trim_start_matches('/'))) {
        _ if !has_access => ("401 Unauthorized", Vec::new()),
        Ok(body) => ("200 OK", body),
        Err(_) => ("404 Not Found", Vec::new())
    };
    let header = if has_access { "" } else { "WWW-Authenticate: Cargo login_url=\"https://example.com/me\"\r\n" };
    write!(stream, "HTTP/1.1 {status}\r\n{header}Content-Length: {}\r\nConnection: close\r\n\r\n", body.len())?;
    Ok(stream.write_all(&body)?)
}
