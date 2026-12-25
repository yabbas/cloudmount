//! Remote services. A provider only has to do two things: list a directory
//! and say how to read a file (a resolvable URL, or a local path).

pub mod alldebrid;
pub mod gdrive;
pub mod github;
pub mod local;
pub mod oauth;

use crate::config::ProviderConfig;
use crate::engine::Resolver;
use crate::error::Result;
use async_trait::async_trait;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

#[derive(Debug, Clone)]
pub struct RemoteEntry {
    /// Provider-specific opaque id (also used as a cache key).
    pub id: String,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
}

impl RemoteEntry {
    pub fn dir(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            is_dir: true,
            size: 0,
            modified: None,
        }
    }
}

pub enum Backing {
    Http(Arc<dyn Resolver>),
    Local(PathBuf),
}

#[async_trait]
pub trait Provider: Send + Sync {
    fn name(&self) -> &str;
    /// List a directory. `""` is the provider root.
    async fn list(&self, dir_id: &str) -> Result<Vec<RemoteEntry>>;
    /// How to read a file returned by `list`.
    fn backing(&self, file: &RemoteEntry) -> Result<Backing>;
}

pub fn build(cfg: &ProviderConfig, client: reqwest::Client) -> anyhow::Result<Arc<dyn Provider>> {
    let name = cfg.display_name();
    Ok(match cfg {
        ProviderConfig::Alldebrid { api_key, .. } => {
            Arc::new(alldebrid::AllDebrid::new(name, api_key.clone(), client))
        }
        ProviderConfig::Gdrive {
            client_id,
            client_secret,
            ..
        } => Arc::new(gdrive::GDrive::new(
            name,
            oauth::GoogleAuth::new(
                client_id.clone(),
                client_secret.clone(),
                client.clone(),
                &cfg.display_name(),
            )?,
            client,
        )),
        ProviderConfig::Github { token, repos, .. } => Arc::new(github::GitHub::new(
            name,
            token.clone(),
            repos.clone(),
            client,
        )?),
        ProviderConfig::Local { path, .. } => Arc::new(local::Local::new(name, path.clone())),
    })
}

/// Shared helper: a resolver that always returns the same URL + headers.
pub struct StaticResolver(pub crate::engine::Resolved);

#[async_trait]
impl Resolver for StaticResolver {
    async fn resolve(&self) -> Result<crate::engine::Resolved> {
        Ok(self.0.clone())
    }
}

/// Check credentials by listing one meaningful directory. Returns a short
/// human-readable summary such as "OK: 12 magnets".
pub async fn test_connection(provider: &dyn Provider, cfg: &ProviderConfig) -> Result<String> {
    let (dir, what) = match cfg {
        ProviderConfig::Alldebrid { .. } => ("magnets", "ready magnets"),
        ProviderConfig::Gdrive { .. } => ("root", "items in My Drive"),
        ProviderConfig::Github { .. } => ("", "owners/organisations"),
        ProviderConfig::Local { .. } => ("", "items"),
    };
    let fut = provider.list(dir);
    let entries = tokio::time::timeout(std::time::Duration::from_secs(30), fut)
        .await
        .map_err(|_| crate::Error::remote("timed out after 30 seconds"))??;
    Ok(format!("Connected: {} {what}", entries.len()))
}
