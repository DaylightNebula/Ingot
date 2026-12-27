use std::{collections::{BTreeMap, HashMap}, env, fs, path::{Path, PathBuf}};

use anyhow::Context;
use nebfs::VirtualFile;
use reqwest::{Response, StatusCode, Url, header::{AUTHORIZATION, HeaderValue}};
use semver::Version;
use serde::Deserialize;

use crate::{PackageSource, hash_bytes, hide_credentials, parse_toml, virtual_file};

/// How the index of crates.io is written, both the git one and the one that is actually used.
const CRATES_IO: [&str; 2] = ["registry+https://github.com/rust-lang/crates.io-index", "sparse+https://index.crates.io/"];

/// Name that cargo reserves for crates.io.
const CRATES_IO_NAME: &str = "crates-io";

/// Start of the urls of indexes that are plain files on a server.
const SPARSE: &str = "sparse+";

/// Placeholders in the download url of a registry.
const MARKERS: [&str; 5] = ["{crate}", "{version}", "{prefix}", "{lowerprefix}", "{sha256-checksum}"];

/// The registries in the config files of cargo, and how to download from them.
///
/// Fields:
/// * folder: Folder that has a folder for each registry.
/// * configs: Settings of every registry, by name.
/// * servers: Registries that were used already, by the url of their index.
#[derive(Default)]
pub struct Registries {
    folder: PathBuf,
    configs: BTreeMap<String, RegistryConfig>,
    servers: HashMap<String, RegistryServer>
}

/// Settings of a registry.  Has no `Debug`, so a token is never shown.
///
/// Fields:
/// * index: Url of the index.
/// * token: Token of the user, for registries that need one.
#[derive(Default, Deserialize)]
struct RegistryConfig {
    index: Option<String>,
    token: Option<String>
}

/// The parts of cargo's `config.toml` and `credentials.toml` that are used.
#[derive(Default, Deserialize)]
struct CargoConfig {
    #[serde(default)]
    registries: BTreeMap<String, RegistryConfig>
}

/// The `config.json` of a registry.
///
/// Fields:
/// * dl: Url that crates are downloaded from, can contain `MARKERS`.
/// * auth_required: Whether every request needs a token.
#[derive(Deserialize)]
struct ServerConfig {
    dl: String,
    #[serde(default, rename = "auth-required")]
    auth_required: bool
}

/// How to send requests to a registry.  Has no `Debug`, so a token is never shown.
///
/// Fields:
/// * index: Url of the index, ends with a slash.
/// * dl: Url that crates are downloaded from.
/// * token: Token to send, `None` if the registry does not need one.
#[derive(Clone)]
pub struct RegistryServer {
    index: String,
    dl: String,
    token: Option<HeaderValue>
}

impl Registries {
    /// Loads the registries that are configured for cargo.
    ///
    /// Like in cargo, the `.cargo/config.toml` that is closest to `start` is preferred, followed by the
    /// files in the home folder of cargo.  Variables like `CARGO_REGISTRIES_NAME_INDEX` replace both.
    ///
    /// # Parameters
    /// * folder: Folder to save the crates of registries to, see `Layout::registries`.
    /// * start: Folder that ingot was started in.
    ///
    /// # Errors
    /// * A config file cannot be read or parsed.
    pub fn load(folder: &Path, start: &Path) -> anyhow::Result<Self> {
        let home = env::var_os("CARGO_HOME")
            .filter(|path| !path.is_empty())
            .map(|path| start.join(path))
            .or_else(|| Some(env::home_dir()?.join(".cargo")));
        Self::load_files(folder, start, home.as_deref())
    }

    /// Loads the registries with a known home folder of cargo.
    fn load_files(folder: &Path, start: &Path, home: Option<&Path>) -> anyhow::Result<Self> {
        let folders = start
            .ancestors()
            .map(|folder| folder.join(".cargo"))
            .chain(home.map(Path::to_path_buf));
        let mut files = folders
            .map(|folder| (folder, "config"))
            .collect::<Vec<_>>();
        files.extend(home.map(|home| (home.to_path_buf(), "credentials")));

        // values of earlier files are kept
        let mut configs = BTreeMap::<String, RegistryConfig>::new();
        for (folder, name) in files {
            for (name, config) in read_config(&folder, name)?.registries {
                let known = configs.entry(name).or_default();
                known.index = known.index.take().or(config.index);
                known.token = known.token.take().or(config.token);
            }
        }

        Ok(Self { folder: folder.to_path_buf(), configs, servers: HashMap::new() })
    }

    /// Finds the registry a dependency comes from.  Other sources are returned unchanged.
    ///
    /// # Parameters
    /// * source: Source from a manifest or an index, a registry can be a name or any form of its url.
    ///
    /// # Errors
    /// * There is no registry with this name.
    /// * The url of the index is not valid, or it is a git repository.
    pub fn find(&mut self, source: &PackageSource) -> anyhow::Result<PackageSource> {
        match source {
            PackageSource::Registry { name } if name == CRATES_IO_NAME => Ok(PackageSource::Cargo),
            PackageSource::Registry { name } => {
                let index = self
                    .index(name)
                    .with_context(|| format!(
                        "Registry {name:?} is not configured, add it to `.cargo/config.toml`:\n\
                        [registries.{name}]\nindex = \"sparse+https://...\""
                    ))?;
                let source = registry_source(&index).with_context(|| format!("Failed to use registry {name:?}"))?;

                // a registry from a variable has to be known to find its token later
                self.configs.entry(name.clone()).or_default().index = Some(index);
                Ok(source)
            },
            PackageSource::Remote { url } => registry_source(url),
            source => Ok(source.clone())
        }
    }

    /// Gets the folder that the crates and index entries of a registry are saved to.
    ///
    /// # Parameters
    /// * url: Url of the index, as returned by `find`.
    pub fn folder(&self, url: &str) -> VirtualFile {
        let host = Url::parse(url.trim_start_matches(SPARSE))
            .ok()
            .and_then(|url| url.host_str().map(|host| host.replace(|c: char| !c.is_ascii_alphanumeric() && c != '.', "_")))
            .unwrap_or_default();
        let hash = hash_bytes(url.as_bytes());
        virtual_file(&self.folder.join(format!("{host}-{}", &hash[..16])))
    }

    /// Gets what is needed to send requests to a registry, asks it for its config the first time.
    ///
    /// # Parameters
    /// * http_client: Client to use for the request.
    /// * source: Registry, as returned by `find`.
    ///
    /// # Errors
    /// * The source is not a registry.
    /// * The registry cannot be reached, or its config is not valid.
    /// * The registry needs a token, but there is none or it is wrong.
    pub async fn server(
        &mut self,
        http_client: &reqwest::Client,
        source: &PackageSource
    ) -> anyhow::Result<RegistryServer> {
        let url = match source {
            PackageSource::Cargo => return Ok(RegistryServer {
                index: "https://index.crates.io/".to_string(),
                dl: "https://static.crates.io/crates/{crate}/{crate}-{version}.crate".to_string(),
                token: None
            }),
            PackageSource::Remote { url } => url,
            source => anyhow::bail!("{source:?} is not a registry")
        };
        if let Some(server) = self.servers.get(url) { return Ok(server.clone()) }

        // only send the token if the registry asks for it
        let index = url.trim_start_matches(SPARSE).to_string();
        let config_url = format!("{index}config.json");
        let mut token = None;
        let mut response = send(http_client, &config_url, None).await?;
        if response.status() == StatusCode::UNAUTHORIZED {
            token = Some(self.token(url)?);
            response = send(http_client, &config_url, token.as_ref()).await?;
        }
        let body = read(response, &config_url)
            .await
            .with_context(|| format!("Failed to load the config of registry {url:?}"))?;
        let config: ServerConfig = serde_json::from_slice(&body)
            .with_context(|| format!("Failed to parse {config_url:?}"))?;
        if !config.auth_required { token = None }
        else if token.is_none() { token = Some(self.token(url)?) }

        let server = RegistryServer { index, dl: config.dl, token };
        self.servers.insert(url.clone(), server.clone());
        Ok(server)
    }

    /// Gets the url of an index from the environment or a config file.
    fn index(&self, name: &str) -> Option<String> {
        variable(name, "INDEX").or_else(|| self.configs.get(name)?.index.clone())
    }

    /// Finds the token for the url of an index.
    fn token(&self, url: &str) -> anyhow::Result<HeaderValue> {
        let is_same = |name: &str| {
            let source = self.index(name).and_then(|index| registry_source(&index).ok());
            matches!(source, Some(PackageSource::Remote { url: other }) if other == url)
        };
        let names = self.configs
            .keys()
            .filter(|name| is_same(name))
            .collect::<Vec<_>>();
        let token = names
            .iter()
            .find_map(|name| variable(name, "TOKEN").or_else(|| self.configs[*name].token.clone()));
        let token = token.with_context(|| match names.first() {
            Some(name) => format!(
                "Registry {name:?} needs a token, run `cargo login --registry {name}` or set {}.  \
                Other credential providers are not supported yet",
                variable_name(name, "TOKEN")
            ),
            None => format!("Registry {url:?} needs a token, add it to `.cargo/config.toml` to give it a name")
        })?;

        // the error does not contain the token
        let mut token = HeaderValue::from_str(token.trim())
            .with_context(|| format!("The token of registry {url:?} has invalid characters"))?;
        token.set_sensitive(true);
        Ok(token)
    }
}

impl RegistryServer {
    /// Downloads the index entries of every published version of a crate.
    ///
    /// # Parameters
    /// * http_client: Client to use for the request.
    /// * name: Name of the crate.
    ///
    /// # Errors
    /// * The registry cannot be reached or does not have the crate.
    pub async fn download_index(&self, http_client: &reqwest::Client, name: &str) -> anyhow::Result<String> {
        let lower = name.to_lowercase();
        let url = format!("{}{}/{lower}", self.index, index_prefix(&lower));
        let response = send(http_client, &url, self.token.as_ref()).await?;
        let body = read(response, &url)
            .await
            .with_context(|| format!("Failed to find crate {name:?}"))?;
        String::from_utf8(body).with_context(|| format!("Failed to read response from {url:?}"))
    }

    /// Downloads the `.crate` archive of a crate, without checking it.
    ///
    /// # Parameters
    /// * http_client: Client to use for the request.
    /// * name: Name of the crate.
    /// * version: Version of the crate.
    /// * checksum: SHA-256 from the index, some registries use it in their urls.
    ///
    /// # Errors
    /// * The registry cannot be reached or does not have this version.
    pub async fn download_crate(
        &self,
        http_client: &reqwest::Client,
        name: &str,
        version: &Version,
        checksum: &str
    ) -> anyhow::Result<Vec<u8>> {
        let url = download_url(&self.dl, name, version, checksum);
        let response = send(http_client, &url, self.token.as_ref()).await?;
        read(response, &url)
            .await
            .with_context(|| format!("Failed to download crate {name} v{version}"))
    }
}

/// Converts the url of an index, so every way to write it is the same source.
///
/// # Parameters
/// * url: Url from a config file, a manifest, an index or `Cargo.lock`.
///
/// # Errors
/// * The url is not valid or contains a password.
/// * The index is a git repository.
pub fn registry_source(url: &str) -> anyhow::Result<PackageSource> {
    let is_crates_io = |known: &str| {
        let known = known.trim_start_matches("registry+");
        url.trim_start_matches("registry+").trim_end_matches('/') == known.trim_end_matches('/')
    };
    if CRATES_IO.into_iter().any(is_crates_io) { return Ok(PackageSource::Cargo) }

    // the url is saved to the lock file, so it must not have a password
    let shown = hide_credentials(url);
    anyhow::ensure!(shown == url, "The index {shown:?} contains a user or password, use a token instead");
    let address = url
        .strip_prefix(SPARSE)
        .with_context(|| format!("The index {url:?} is a git repository, only \"sparse+https://...\" is supported"))?;
    let mut address = Url::parse(address).with_context(|| format!("The index {url:?} is not a valid url"))?;
    anyhow::ensure!(
        ["http", "https"].contains(&address.scheme()) && address.query().is_none() && address.fragment().is_none(),
        "The index {url:?} is not a valid http url"
    );
    if !address.path().ends_with('/') { address.set_path(&format!("{}/", address.path())); }
    Ok(PackageSource::Remote { url: format!("{SPARSE}{address}") })
}

/// Reads `name.toml` in a folder of cargo, or the older `name`.  Empty if there is neither.
fn read_config(folder: &Path, name: &str) -> anyhow::Result<CargoConfig> {
    // cargo prefers the older name if both exist
    let file = [name.to_string(), format!("{name}.toml")]
        .into_iter()
        .map(|name| folder.join(name))
        .find(|file| file.is_file());
    let Some(file) = file else { return Ok(CargoConfig::default()) };
    let content = fs::read_to_string(&file).with_context(|| format!("Failed to read {file:?}"))?;

    // errors show the line with the problem, which can be a token
    parse_toml(&content).map_err(|error| {
        if content.contains("token") { anyhow::anyhow!("Failed to parse {file:?}") }
        else { error.context(format!("Failed to parse {file:?}")) }
    })
}

/// Gets the name of the variable for a setting of a registry.
fn variable_name(name: &str, setting: &str) -> String {
    format!("CARGO_REGISTRIES_{}_{setting}", name.to_uppercase().replace('-', "_"))
}

/// Gets a setting of a registry from the environment.
fn variable(name: &str, setting: &str) -> Option<String> {
    env::var(variable_name(name, setting))
        .ok()
        .filter(|value| !value.is_empty())
}

/// Gets the folder of a crate in an index, for example `se/rd`.
fn index_prefix(name: &str) -> String {
    match name.len() {
        1 | 2 => name.len().to_string(),
        3 => format!("3/{}", &name[..1]),
        _ => format!("{}/{}", &name[..2], &name[2..4])
    }
}

/// Gets the download url of a crate, `dl` is from the config of its registry.
fn download_url(dl: &str, name: &str, version: &Version, checksum: &str) -> String {
    if !MARKERS.iter().any(|marker| dl.contains(marker)) {
        return format!("{}/{name}/{version}/download", dl.trim_end_matches('/'))
    }

    dl.replace("{crate}", name)
        .replace("{version}", &version.to_string())
        .replace("{prefix}", &index_prefix(name))
        .replace("{lowerprefix}", &index_prefix(&name.to_lowercase()))
        .replace("{sha256-checksum}", checksum)
}

/// Sends a request, with the token of the registry if it needs one.
async fn send(http_client: &reqwest::Client, url: &str, token: Option<&HeaderValue>) -> anyhow::Result<Response> {
    let mut request = http_client.get(url);
    if let Some(token) = token { request = request.header(AUTHORIZATION, token.clone()); }
    request
        .send()
        .await
        .with_context(|| format!("Failed to request {url:?}"))
}

/// Reads a response, `url` is only used for errors.
async fn read(response: Response, url: &str) -> anyhow::Result<Vec<u8>> {
    let status = response.status();
    anyhow::ensure!(
        ![StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN].contains(&status),
        "Access to {url:?} was denied ({status}), check the token of the registry"
    );
    let bytes = response
        .error_for_status()?
        .bytes()
        .await
        .with_context(|| format!("Failed to read response from {url:?}"))?;
    Ok(bytes.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolver::test_packages::{message, test_folder};

    /// Creates the source of a registry with a normalized url.
    fn remote(url: &str) -> PackageSource { PackageSource::Remote { url: url.to_string() } }

    #[test]
    fn urls_of_an_index_are_normalized() -> anyhow::Result<()> {
        for url in ["sparse+https://Example.com/index", "sparse+https://example.com:443/index/"] {
            assert_eq!(registry_source(url)?, remote("sparse+https://example.com/index/"));
        }
        for url in [
            "https://github.com/rust-lang/crates.io-index",
            "registry+https://github.com/rust-lang/crates.io-index",
            "sparse+https://index.crates.io/"
        ] {
            assert_eq!(registry_source(url)?, PackageSource::Cargo);
        }

        // errors never show a password
        for (url, expected) in [
            ("https://example.com/index", "is a git repository"),
            ("sparse+ftp://example.com", "not a valid http url"),
            ("sparse+https://me:hunter2@example.com/", "use a token instead")
        ] {
            let error = message(registry_source(url));
            assert!(error.contains(expected) && !error.contains("hunter2"), "{error}");
        }
        Ok(())
    }

    #[test]
    fn download_urls_support_every_marker() {
        let version = Version::new(1, 2, 3);
        let url = |dl: &str| download_url(dl, "Gearbox", &version, "sum");
        assert_eq!(url("https://a/dl"), "https://a/dl/Gearbox/1.2.3/download");
        assert_eq!(url("https://a/dl/"), "https://a/dl/Gearbox/1.2.3/download");
        assert_eq!(
            url("https://a/{prefix}/{lowerprefix}/{crate}-{version}?{sha256-checksum}"),
            "https://a/Ge/ar/ge/ar/Gearbox-1.2.3?sum"
        );
        assert_eq!(["a", "ab", "abc", "abcd"].map(index_prefix), ["1", "2", "3/a", "ab/cd"]);
    }

    #[test]
    fn the_closest_config_is_preferred() -> anyhow::Result<()> {
        let root = test_folder("registry-config")?;
        let home = root.join("home");
        for (file, content) in [
            ("a/.cargo/config.toml", "[build]\njobs = 1\n[registries.one]\nindex = \"sparse+https://close/\""),
            (".cargo/config.toml", "[registries]\none.index = \"sparse+https://far/\"\ntwo.index = \"sparse+https://two/\""),
            ("home/config.toml", "[registries.three]\nindex = \"sparse+https://three/\""),
            ("home/credentials.toml", "[registries.one]\ntoken = \"secret\"")
        ] {
            let file = root.join(file);
            fs::create_dir_all(file.parent().context("File has no folder")?)?;
            fs::write(file, content)?;
        }

        let mut registries = Registries::load_files(&root, &root.join("a"), Some(&home))?;
        let mut find = |name: &str| registries.find(&PackageSource::Registry { name: name.to_string() });
        assert_eq!(find("one")?, remote("sparse+https://close/"));
        assert_eq!(find("two")?, remote("sparse+https://two/"));
        assert_eq!(find("three")?, remote("sparse+https://three/"));
        assert_eq!(find("crates-io")?, PackageSource::Cargo);
        assert!(message(find("four")).contains("\"four\" is not configured"));

        // a token belongs to the url, and only cargo's own files are needed to find it
        assert_eq!(registries.token("sparse+https://close/")?.to_str()?, "secret");
        assert!(message(registries.token("sparse+https://two/")).contains("cargo login --registry two"));
        assert!(message(registries.token("sparse+https://other/")).contains("needs a token"));

        // a broken file does not show its token
        fs::write(home.join("credentials.toml"), "[registries.one]\ntoken = \"secret")?;
        let error = message(Registries::load_files(&root, &root, Some(&home)).map(|_| ()));
        assert!(error.contains("credentials.toml") && !error.contains("secret"), "{error}");

        fs::remove_dir_all(&root)?;
        Ok(())
    }
}
