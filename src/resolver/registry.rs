use std::{collections::{BTreeMap, HashMap}, env, fs, path::{Path, PathBuf}};

use anyhow::Context;
use nebfs::VirtualFile;
use reqwest::{Response, StatusCode, Url, header::AUTHORIZATION};
use semver::Version;
use serde::{Deserialize, de::DeserializeOwned};

use crate::{CredentialConfig, GitIndex, Location, PackageSource, Patch, Provider, ProviderConfig, SourceConfig, Token, TokenRequest, find_location, hash_bytes, hide_credentials, parse_toml, provider_variable, repository_id, variable_name, virtual_file};

/// How the index of crates.io is written, both the git one and the one that is actually used.
const CRATES_IO: [&str; 2] = ["registry+https://github.com/rust-lang/crates.io-index", "sparse+https://index.crates.io/"];

/// Name that cargo reserves for crates.io.
pub const CRATES_IO_NAME: &str = "crates-io";

/// Start of the urls of indexes that are plain files on a server.
const SPARSE: &str = "sparse+";

/// Start of the urls of indexes in git repositories, optional in config files.
const GIT: &str = "registry+";

/// Placeholders in the download url of a registry.
const MARKERS: [&str; 5] = ["{crate}", "{version}", "{prefix}", "{lowerprefix}", "{sha256-checksum}"];

/// The registries in the config files of cargo, and how to download from them.
///
/// Fields:
/// * folder: Folder that has a folder for each registry.
/// * configs: Settings of every registry, by name.
/// * addresses: Urls of indexes in git as the user wrote them, by the url that identifies them.
/// * credentials: Providers of tokens for every registry.
/// * servers: Registries that were used already, by the url of their index.
/// * patches: Entries of `[patch]` in the same files, these replace the ones of a manifest.
/// * sources: Every `[source]` section by name, these can replace registries.
#[derive(Default)]
pub struct Registries {
    folder: PathBuf,
    patches: Vec<Patch>,
    sources: BTreeMap<String, SourceConfig>,
    configs: BTreeMap<String, RegistryConfig>,
    addresses: HashMap<String, String>,
    credentials: CredentialConfig,
    servers: HashMap<String, RegistryServer>
}

/// Settings of a registry.  Has no `Debug`, so a token is never shown.
///
/// Fields:
/// * index: Url of the index.
/// * token: Token of the user, for registries that need one.
/// * credential_provider: Program that has the token instead.
/// * provider: The same with the path of the program, set while the files are combined.
#[derive(Default, Deserialize)]
struct RegistryConfig {
    index: Option<String>,
    token: Option<String>,
    #[serde(default, rename = "credential-provider")]
    credential_provider: Option<ProviderConfig>,
    #[serde(skip)]
    provider: Option<Provider>
}

/// Settings for every registry.
///
/// Fields:
/// * providers: Programs that have tokens, the last one is preferred.
#[derive(Default, Deserialize)]
struct SharedConfig {
    #[serde(default, rename = "global-credential-providers")]
    providers: Vec<String>
}

/// The parts of cargo's `config.toml` and `credentials.toml` that are used.
///
/// Fields:
/// * registries: Settings of every registry, by name.
/// * registry: Settings for all of them.
/// * aliases: Names for credential providers.
/// * patch: Replacements for packages, see `Patch`.
/// * source: Replacements for registries, see `SourceConfig`.
#[derive(Default, Deserialize)]
struct CargoConfig {
    #[serde(default)]
    registries: BTreeMap<String, RegistryConfig>,
    #[serde(default)]
    registry: SharedConfig,
    #[serde(default, rename = "credential-alias")]
    aliases: BTreeMap<String, ProviderConfig>,
    #[serde(default)]
    patch: toml::Table,
    #[serde(default)]
    source: BTreeMap<String, SourceConfig>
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
/// * index: Where the files of the index are.
/// * is_latest: Whether the index has everything that was published until now.
/// * dl: Url that crates are downloaded from.
/// * token: Token to send, `None` if the registry does not need one.
#[derive(Clone)]
pub struct RegistryServer {
    index: IndexFiles,
    is_latest: bool,
    dl: String,
    token: Option<Token>
}

/// The files of an index.
///
/// Variants:
/// * Sparse: Url of a folder on a server, ends with a slash.
/// * Git: Repository that was already fetched.
#[derive(Clone)]
enum IndexFiles {
    Sparse(String),
    Git(GitIndex)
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
        let mut patches = Vec::<Patch>::new();
        let mut sources = BTreeMap::<String, SourceConfig>::new();
        let mut credentials = CredentialConfig::default();
        for (folder, name) in files {
            let config = read_config::<CargoConfig>(&folder, name)?;

            // like in cargo, paths start at the folder that has the `.cargo` folder
            let base = folder.parent().unwrap_or(&folder);
            for patch in Patch::parse(&config.patch, &folder.join("config.toml"), base)? {
                if !patches.iter().any(|known| known.is_same_entry(&patch)) { patches.push(patch); }
            }
            for (name, source) in config.source { sources.entry(name).or_default().merge(source, base); }
            for (name, config) in config.registries {
                let known = configs.entry(name).or_default();
                known.index = known.index.take().or(config.index);
                known.token = known.token.take().or(config.token);
                known.provider = known.provider
                    .take()
                    .or_else(|| Some(config.credential_provider?.into_provider(base)));
            }

            // lists are combined, the last provider is preferred
            let providers = config.registry.providers
                .into_iter()
                .map(|provider| ProviderConfig::Text(provider).into_provider(base));
            credentials.providers.splice(0..0, providers);
            for (name, provider) in config.aliases {
                credentials.aliases.entry(name).or_insert_with(|| provider.into_provider(base));
            }
        }
        if let Some(names) = provider_variable("CARGO_REGISTRY_GLOBAL_CREDENTIAL_PROVIDERS") {
            credentials.providers = names.into_iter().map(|name| vec![name]).collect();
        }

        let mut registries = Self { folder: folder.to_path_buf(), patches, sources, configs, credentials, ..Default::default() };
        let urls = registries.sources
            .values()
            .filter_map(|source| source.registry().map(str::to_string))
            .collect::<Vec<_>>();
        for url in urls { registries.remember_address(&url); }
        Ok(registries)
    }

    /// Gets the entries of `[patch]` in the config files.
    pub fn patches(&self) -> &[Patch] { &self.patches }

    /// Finds the registry that a name or url in `[patch]` is for, `None` if it is a git repository.
    ///
    /// # Parameters
    /// * target: `crates-io`, the name of a registry or a url.
    ///
    /// # Errors
    /// * The target is neither a url nor the name of a registry.
    pub fn find_patched(&mut self, target: &str) -> anyhow::Result<Option<PackageSource>> {
        if target == CRATES_IO_NAME || self.index(target).is_some() {
            return self.find(&PackageSource::Registry { name: target.to_string() }).map(Some)
        }
        anyhow::ensure!(
            target.contains(':'),
            "{target:?} is patched, but it is not a url or the name of a registry"
        );
        Ok(registry_source(target).ok())
    }

    /// Finds the registry a dependency comes from.  Other sources are returned unchanged.
    ///
    /// # Parameters
    /// * source: Source from a manifest or an index, a registry can be a name or any form of its url.
    ///
    /// # Errors
    /// * There is no registry with this name.
    /// * The url of the index is not valid.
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

                self.remember_address(&index);

                // a registry from a variable has to be known to find its token later
                self.configs.entry(name.clone()).or_default().index = Some(index);
                Ok(source)
            },
            PackageSource::Remote { url } => {
                self.remember_address(url);
                registry_source(url)
            },
            source => Ok(source.clone())
        }
    }

    /// Finds where the packages of a source are really loaded from, it can be replaced in the config files.
    ///
    /// # Parameters
    /// * source: Registry as returned by `find`, or a git repository.
    ///
    /// # Errors
    /// * The replacement cannot be used, see `find_location`.
    pub fn location(&self, source: &PackageSource) -> anyhow::Result<Location> {
        if self.sources.is_empty() { return Ok(Location::Source(source.clone())) }
        find_location(&self.sources, |name| self.index(name), source)
    }

    /// Gets the folder for the files of a package that is not from the registry it belongs to.
    ///
    /// # Parameters
    /// * hash: Hash of the content of the package.
    pub fn content_folder(&self, hash: &str) -> PathBuf {
        self.folder.join(format!("content-{}", &hash[..hash.len().min(16)]))
    }

    /// Gets the folder that the crates and index entries of a registry are saved to.
    ///
    /// # Parameters
    /// * url: Url of the index, as returned by `find`.
    pub fn folder(&self, url: &str) -> VirtualFile {
        let host = Url::parse(url.trim_start_matches(SPARSE).trim_start_matches(GIT))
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
    /// * needs_latest: Whether an index in git has to be fetched again, if this did not happen yet.
    ///
    /// # Errors
    /// * The source is not a registry.
    /// * The registry cannot be reached, or its config is not valid.
    /// * The registry needs a token, but there is none or it is wrong.
    pub async fn server(
        &mut self,
        http_client: &reqwest::Client,
        source: &PackageSource,
        needs_latest: bool
    ) -> anyhow::Result<RegistryServer> {
        let url = match source {
            PackageSource::Cargo => return Ok(RegistryServer {
                index: IndexFiles::Sparse("https://index.crates.io/".to_string()),
                is_latest: true,
                dl: "https://static.crates.io/crates/{crate}/{crate}-{version}.crate".to_string(),
                token: None
            }),
            PackageSource::Remote { url } => url,
            source => anyhow::bail!("{source:?} is not a registry")
        };
        let known = self.servers.get(url).filter(|server| server.is_latest || !needs_latest);
        if let Some(mut server) = known.cloned() {
            // some tokens can only be used once or for some time
            if server.token.as_ref().is_some_and(|token| !token.is_usable()) {
                server.token = Some(self.token(url, &[]).await?);
            }
            self.save_server(url, &server);
            return Ok(server)
        }
        let mut server = match url.strip_prefix(GIT) {
            Some(address) => {
                let address = self.addresses.get(url).map_or(address, String::as_str);
                self.git_server(url, address, needs_latest).await?
            },
            None => self.sparse_server(http_client, url).await?
        };
        if server.token.is_some() { self.warn_ignored_token(url); }

        // the token may only be allowed for the request that loaded the config
        if server.token.as_ref().is_some_and(|token| !token.is_usable()) {
            server.token = Some(self.token(url, &[]).await?);
        }
        self.save_server(url, &server);
        Ok(server)
    }

    /// Remembers a server.  The caller sends one request with its token, so that counts as used.
    fn save_server(&mut self, url: &str, server: &RegistryServer) {
        let mut server = server.clone();
        if let Some(token) = &mut server.token { token.is_used = true; }
        self.servers.insert(url.to_string(), server);
    }

    /// Opens a registry whose index is in git, `address` is the url to fetch it from.
    async fn git_server(&self, url: &str, address: &str, needs_latest: bool) -> anyhow::Result<RegistryServer> {
        let index = GitIndex::open(&self.folder.join("git"), address, needs_latest)
            .await
            .with_context(|| format!("Failed to load the index of registry {url:?}"))?;
        let body = index
            .read("config.json")
            .await?
            .with_context(|| format!("The index of registry {url:?} has no config.json"))?;
        let config: ServerConfig = serde_json::from_slice(&body)
            .with_context(|| format!("Failed to parse the config.json of registry {url:?}"))?;

        // git signs in on its own, the token is only for downloads
        let token = if config.auth_required { Some(self.token(url, &[]).await?) } else { None };
        Ok(RegistryServer { index: IndexFiles::Git(index), is_latest: needs_latest, dl: config.dl, token })
    }

    /// Asks a registry with a sparse index for its config.
    async fn sparse_server(&self, http_client: &reqwest::Client, url: &str) -> anyhow::Result<RegistryServer> {
        // only send the token if the registry asks for it
        let index = url.trim_start_matches(SPARSE).to_string();
        let config_url = format!("{index}config.json");
        let mut token = None;
        let mut response = send(http_client, &config_url, None).await?;
        if response.status() == StatusCode::UNAUTHORIZED {
            let headers = response
                .headers()
                .iter()
                .filter_map(|(name, value)| Some(format!("{name}: {}", value.to_str().ok()?)))
                .collect::<Vec<_>>();
            let mut found = self.token(url, &headers).await?;
            response = send(http_client, &config_url, Some(&found)).await?;
            found.is_used = true;
            token = Some(found);
        }
        let body = read(response, &config_url)
            .await
            .with_context(|| format!("Failed to load the config of registry {url:?}"))?;
        let config: ServerConfig = serde_json::from_slice(&body)
            .with_context(|| format!("Failed to parse {config_url:?}"))?;
        if !config.auth_required { token = None }
        else if token.is_none() { token = Some(self.token(url, &[]).await?) }

        Ok(RegistryServer { index: IndexFiles::Sparse(index), is_latest: true, dl: config.dl, token })
    }

    /// Remembers how the url of an index in git was written, some servers need the `.git` at its end.
    fn remember_address(&mut self, url: &str) {
        let Ok(PackageSource::Remote { url: id }) = registry_source(url) else { return };
        let address = url.trim_start_matches(GIT);
        if id.strip_prefix(GIT).is_some_and(|id| id != address) { self.addresses.insert(id, address.to_string()); }
    }

    /// Gets the url of an index from the environment or a config file.
    fn index(&self, name: &str) -> Option<String> {
        variable(name, "INDEX").or_else(|| self.configs.get(name)?.index.clone())
    }

    /// Lists the names that the user gave a registry.
    fn names<'a>(&'a self, url: &'a str) -> impl Iterator<Item = &'a String> {
        self.configs.keys().filter(move |name| {
            let source = self.index(name).and_then(|index| registry_source(&index).ok());
            matches!(source, Some(PackageSource::Remote { url: other }) if other == url)
        })
    }

    /// Gets the token of a registry from the environment or a file of cargo.
    fn stored_token(&self, name: &str) -> Option<String> {
        variable(name, "TOKEN").or_else(|| self.configs.get(name)?.token.clone())
    }

    /// Gets the credential provider of a single registry, if it has one.
    fn provider(&self, name: &str) -> Option<Provider> {
        provider_variable(&variable_name(name, "CREDENTIAL_PROVIDER"))
            .or_else(|| self.configs.get(name)?.provider.clone())
    }

    /// Finds the token for the url of an index, `headers` are from the response that asked for it.
    async fn token(&self, url: &str, headers: &[String]) -> anyhow::Result<Token> {
        // providers know the url like it is in the config
        let index_url = match url.strip_prefix(GIT) {
            Some(address) => self.addresses.get(url).map_or(address, String::as_str),
            None => url
        };

        // prefer a name that has a token or provider, the same registry can have several
        let names = self.names(url).collect::<Vec<_>>();
        let name = names
            .iter()
            .find(|name| self.provider(name).is_some() || self.stored_token(name).is_some())
            .or(names.first())
            .map(|name| name.as_str());
        let request = TokenRequest { index_url, name, headers, stored: name.and_then(|name| self.stored_token(name)) };
        let provider = name.and_then(|name| self.provider(name));
        self.credentials.find_token(provider.as_ref(), &request).await
    }

    /// Shows a warning if a registry has both a token and a provider, like in cargo only the second is used.
    fn warn_ignored_token(&self, url: &str) {
        for name in self.names(url) {
            let Some(provider) = self.provider(name) else { continue };
            if provider.first().is_some_and(|provider| provider == "cargo:token") { continue }
            if self.stored_token(name).is_none() { continue }
            eprintln!("warning: The token of registry {name:?} is ignored, since it has a credential provider");
        }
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
        let path = format!("{}/{lower}", index_prefix(&lower));
        let url = match &self.index {
            IndexFiles::Sparse(index) => format!("{index}{path}"),
            IndexFiles::Git(index) => {
                let body = index
                    .read(&path)
                    .await?
                    .with_context(|| format!("There is no crate {name:?} in the index"))?;
                return String::from_utf8(body).with_context(|| format!("{path:?} in the index is not text"))
            }
        };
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
pub fn registry_source(url: &str) -> anyhow::Result<PackageSource> {
    let is_crates_io = |known: &str| {
        let known = known.trim_start_matches("registry+");
        url.trim_start_matches("registry+").trim_end_matches('/') == known.trim_end_matches('/')
    };
    if CRATES_IO.into_iter().any(is_crates_io) { return Ok(PackageSource::Cargo) }

    // the url is saved to the lock file, so it must not have a password
    let shown = hide_credentials(url);
    anyhow::ensure!(shown == url, "The index {shown:?} contains a user or password, use a token instead");
    let Some(address) = url.strip_prefix(SPARSE) else {
        // anything else is a git repository
        let address = url.trim_start_matches(GIT);
        anyhow::ensure!(
            address.contains("://"),
            "The index {url:?} is not a url, it has to be like \"sparse+https://...\", \"https://...\" or \"ssh://git@...\""
        );
        return Ok(PackageSource::Remote { url: format!("{GIT}{}", repository_id(address)?) })
    };
    let mut address = Url::parse(address).with_context(|| format!("The index {url:?} is not a valid url"))?;
    anyhow::ensure!(
        ["http", "https"].contains(&address.scheme()) && address.query().is_none() && address.fragment().is_none(),
        "The index {url:?} is not a valid http url"
    );
    if !address.path().ends_with('/') { address.set_path(&format!("{}/", address.path())); }
    Ok(PackageSource::Remote { url: format!("{SPARSE}{address}") })
}

/// Reads `name.toml` in a folder of cargo, or the older `name`.  Empty if there is neither.
pub(crate) fn read_config<T: Default + DeserializeOwned>(folder: &Path, name: &str) -> anyhow::Result<T> {
    // cargo prefers the older name if both exist
    let file = [name.to_string(), format!("{name}.toml")]
        .into_iter()
        .map(|name| folder.join(name))
        .find(|file| file.is_file());
    let Some(file) = file else { return Ok(T::default()) };
    let content = fs::read_to_string(&file).with_context(|| format!("Failed to read {file:?}"))?;

    // errors show the line with the problem, which can be a token
    parse_toml(&content).map_err(|error| {
        if content.contains("token") { anyhow::anyhow!("Failed to parse {file:?}") }
        else { error.context(format!("Failed to parse {file:?}")) }
    })
}

/// Gets a setting of a registry from the environment.
fn variable(name: &str, setting: &str) -> Option<String> {
    env::var(variable_name(name, setting))
        .ok()
        .filter(|value| !value.is_empty())
}

/// Gets the folder of a crate in an index, for example `se/rd`.
///
/// # Parameters
/// * name: Name of the crate, only has ASCII characters.
pub fn index_prefix(name: &str) -> String {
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
async fn send(http_client: &reqwest::Client, url: &str, token: Option<&Token>) -> anyhow::Result<Response> {
    let mut request = http_client.get(url);
    if let Some(token) = token { request = request.header(AUTHORIZATION, token.value.clone()); }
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

        for url in ["https://Example.com/index.git", "registry+https://example.com/index", "https://example.com/index/"] {
            assert_eq!(registry_source(url)?, remote("registry+https://example.com/index"));
        }

        // errors never show a password
        for (url, expected) in [
            ("example.com/index", "is not a url"),
            ("registry+https://me:hunter2@example.com/", "use a token instead"),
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

    #[tokio::test]
    async fn the_closest_config_is_preferred() -> anyhow::Result<()> {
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
        assert_eq!(registries.token("sparse+https://close/", &[]).await?.value.to_str()?, "secret");
        for (url, expected) in [
            ("sparse+https://two/", "cargo login --registry two"),
            ("sparse+https://other/", "to give it a name")
        ] {
            let error = message(registries.token(url, &[]).await.map(|_| ()));
            assert!(error.contains("needs a token") && error.contains(expected), "{error}");
        }

        // a broken file does not show its token
        fs::write(home.join("credentials.toml"), "[registries.one]\ntoken = \"secret")?;
        let error = message(Registries::load_files(&root, &root, Some(&home)).map(|_| ()));
        assert!(error.contains("credentials.toml") && !error.contains("secret"), "{error}");

        fs::remove_dir_all(&root)?;
        Ok(())
    }
}
