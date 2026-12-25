use std::collections::HashMap;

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
    version: String,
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
    VersionOnly(String),
    Local {
        path: String,
        #[serde(default)]
        features: Vec<String>
    },
    Remote {
        version: String,
        #[serde(default)]
        repository: Option<String>,
        #[serde(default)]
        features: Vec<String>
    },
    Git {
        git: String,
        commit: String,
        #[serde(default)]
        repository: Option<String>,
        #[serde(default)]
        features: Vec<String>
    }
}
