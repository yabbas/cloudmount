use super::{Backing, Provider, RemoteEntry};
use crate::error::{Error, Result};
use async_trait::async_trait;
use std::path::PathBuf;

/// Exposes a local folder. Mainly for testing archive browsing offline.
pub struct Local {
    name: String,
    root: PathBuf,
}

impl Local {
    pub fn new(name: String, root: PathBuf) -> Self {
        Self { name, root }
    }
}

#[async_trait]
impl Provider for Local {
    fn name(&self) -> &str {
        &self.name
    }

    async fn list(&self, dir_id: &str) -> Result<Vec<RemoteEntry>> {
        let dir = if dir_id.is_empty() {
            self.root.clone()
        } else {
            self.root.join(dir_id)
        };
        let mut out = Vec::new();
        let mut rd = tokio::fs::read_dir(&dir).await?;
        while let Some(e) = rd.next_entry().await? {
            let md = e.metadata().await?;
            let name = e.file_name().to_string_lossy().into_owned();
            let id = if dir_id.is_empty() {
                name.clone()
            } else {
                format!("{dir_id}/{name}")
            };
            out.push(RemoteEntry {
                id,
                name,
                is_dir: md.is_dir(),
                size: if md.is_dir() { 0 } else { md.len() },
                modified: md.modified().ok(),
            });
        }
        Ok(out)
    }

    fn backing(&self, file: &RemoteEntry) -> Result<Backing> {
        if file.id.split('/').any(|c| c == "..") {
            return Err(Error::NotFound(file.id.clone()));
        }
        Ok(Backing::Local(self.root.join(&file.id)))
    }
}
