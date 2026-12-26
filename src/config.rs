use std::{collections::HashMap, path::PathBuf};

use getset::Getters;
use serde::{Serialize, Deserialize};

use crate::Edition;

#[derive(Debug, Serialize, Deserialize, Getters)]
pub struct Config {
    #[getset(get = "pub")]
    package: PackageConfig,
    #[getset(get = "pub")]
    #[serde(default)]
    repositories: HashMap<String, RepositoryConfig>,
    #[getset(get = "pub")]
    #[serde(default)]
    dependencies: HashMap<String, DependencyConfig>,
    #[getset(get = "pub")]
    #[serde(default)]
    features: HashMap<String, Vec<String>>
}

#[derive(Debug, Serialize, Deserialize, Getters)]
pub struct PackageConfig {
    #[getset(get = "pub")]
    name: String,
    #[getset(get = "pub")]
    version: semver::Version,
    #[getset(get = "pub")]
    edition: Edition
}

#[derive(Debug, Serialize, Deserialize, Getters)]
pub struct RepositoryConfig {
    #[getset(get = "pub")]
    url: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DependencyConfig {
    VersionOnly(semver::Version),
    Local {
        path: PathBuf,
        #[serde(default)]
        features: Vec<String>
    },
    Remote {
        version: semver::Version,
        #[serde(default)]
        repository: Option<String>,
        #[serde(default)]
        features: Vec<String>
    },
    Git {
        url: String,
        commit: String,
        #[serde(default)]
        branch: Option<String>,
        #[serde(default)]
        features: Vec<String>
    }
}
