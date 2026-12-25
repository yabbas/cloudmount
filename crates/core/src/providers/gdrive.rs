//! Google Drive (API v3).
//!
//! Layout: `My Drive\`, `Shared with me\`, `Shared drives\<drive>\`.
//! Google Docs/Sheets/Slides have no binary content and are skipped.
//! Files are read with `files/{id}?alt=media` + `Range`, so seeking in a
//! video or reading one member of a zip only downloads what is needed.

use super::oauth::GoogleAuth;
use super::{Backing, Provider, RemoteEntry};
use crate::engine::{Resolved, Resolver};
use crate::error::{Error, Result};
use crate::util::parse_rfc3339;
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;

const API: &str = "https://www.googleapis.com/drive/v3";
const FOLDER: &str = "application/vnd.google-apps.folder";
const SHORTCUT: &str = "application/vnd.google-apps.shortcut";

pub struct GDrive {
    name: String,
    auth: Arc<GoogleAuth>,
    http: reqwest::Client,
}

impl GDrive {
    pub fn new(name: String, auth: GoogleAuth, http: reqwest::Client) -> Self {
        Self {
            name,
            auth: Arc::new(auth),
            http,
        }
    }

    pub fn auth(&self) -> Arc<GoogleAuth> {
        self.auth.clone()
    }

    async fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        let (token, _) = self.auth.token().await?;
        let resp = self
            .http
            .get(format!("{API}{path}"))
            .bearer_auth(token)
            .query(query)
            .send()
            .await?;
        let status = resp.status();
        let v: Value = resp.json().await?;
        if !status.is_success() {
            return Err(Error::remote(format!(
                "Google Drive {status}: {}",
                v["error"]["message"]
            )));
        }
        Ok(v)
    }

    async fn query_files(&self, q: &str) -> Result<Vec<RemoteEntry>> {
        let mut out = Vec::new();
        let mut page: Option<String> = None;
        loop {
            let mut params = vec![
                ("q", q),
                ("pageSize", "1000"),
                (
                    "fields",
                    "nextPageToken,files(id,name,mimeType,size,modifiedTime,shortcutDetails)",
                ),
                ("supportsAllDrives", "true"),
                ("includeItemsFromAllDrives", "true"),
                ("corpora", "allDrives"),
            ];
            if let Some(p) = page.as_deref() {
                params.push(("pageToken", p));
            }
            let v = self.get("/files", &params).await?;
            for f in v["files"].as_array().into_iter().flatten() {
                let mut id = f["id"].as_str().unwrap_or_default().to_string();
                let mut mime = f["mimeType"].as_str().unwrap_or_default().to_string();
                if mime == SHORTCUT {
                    id = f["shortcutDetails"]["targetId"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                    mime = f["shortcutDetails"]["targetMimeType"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                }
                let is_dir = mime == FOLDER;
                if !is_dir && mime.starts_with("application/vnd.google-apps.") {
                    continue; // Docs, Sheets, forms, ...: no downloadable bytes
                }
                out.push(RemoteEntry {
                    id,
                    name: f["name"].as_str().unwrap_or("unnamed").to_string(),
                    is_dir,
                    size: f["size"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0),
                    modified: f["modifiedTime"].as_str().and_then(parse_rfc3339),
                });
            }
            match v["nextPageToken"].as_str() {
                Some(t) => page = Some(t.to_string()),
                None => break,
            }
        }
        Ok(out)
    }
}

#[async_trait]
impl Provider for GDrive {
    fn name(&self) -> &str {
        &self.name
    }

    async fn list(&self, dir_id: &str) -> Result<Vec<RemoteEntry>> {
        match dir_id {
            "" => Ok(vec![
                RemoteEntry::dir("root", "My Drive"),
                RemoteEntry::dir("~shared", "Shared with me"),
                RemoteEntry::dir("~drives", "Shared drives"),
            ]),
            "~shared" => {
                self.query_files("sharedWithMe = true and trashed = false")
                    .await
            }
            "~drives" => {
                let v = self.get("/drives", &[("pageSize", "100")]).await?;
                Ok(v["drives"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|d| Some(RemoteEntry::dir(d["id"].as_str()?, d["name"].as_str()?)))
                    .collect())
            }
            id => {
                if id.contains('\'') || id.contains('\\') {
                    return Err(Error::NotFound(id.into()));
                }
                self.query_files(&format!("'{id}' in parents and trashed = false"))
                    .await
            }
        }
    }

    fn backing(&self, file: &RemoteEntry) -> Result<Backing> {
        Ok(Backing::Http(Arc::new(DriveMedia {
            auth: self.auth.clone(),
            id: file.id.clone(),
        })))
    }
}

struct DriveMedia {
    auth: Arc<GoogleAuth>,
    id: String,
}

#[async_trait]
impl Resolver for DriveMedia {
    async fn resolve(&self) -> Result<Resolved> {
        let (token, valid) = self.auth.token().await?;
        Ok(Resolved {
            url: format!(
                "{API}/files/{}?alt=media&supportsAllDrives=true",
                urlencoding::encode(&self.id)
            ),
            headers: vec![("Authorization".into(), format!("Bearer {token}"))],
            valid_for: Some(valid),
        })
    }
}
