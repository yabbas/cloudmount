//! AllDebrid (API v4 / v4.1).
//!
//! Layout:
//! ```text
//! AllDebrid\
//!   Magnets\<magnet name>\<files and folders of the torrent>
//!   Saved Links\<file>
//!   History\<file>
//! ```
//! File ids hold the AllDebrid (locked) link; reading resolves it through
//! `/v4/link/unlock` to a direct, range-capable download URL.

use super::{Backing, Provider, RemoteEntry};
use crate::engine::{Resolved, Resolver};
use crate::error::{Error, Result};
use crate::util::from_unix;
use async_trait::async_trait;
use moka::future::Cache;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

const API: &str = "https://api.alldebrid.com";

#[derive(Clone)]
struct Api {
    key: String,
    client: reqwest::Client,
}

impl Api {
    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        form: &[(&str, String)],
    ) -> Result<Value> {
        let url = format!("{API}{path}");
        let mut req = self
            .client
            .request(method.clone(), &url)
            .bearer_auth(&self.key);
        if method == reqwest::Method::GET {
            req = req.query(form);
        } else {
            req = req.form(form);
        }
        let v: Value = req.send().await?.json().await?;
        if v["status"] == "success" {
            Ok(v["data"].clone())
        } else {
            let code = v["error"]["code"].as_str().unwrap_or("UNKNOWN");
            let msg = v["error"]["message"].as_str().unwrap_or("");
            if code.starts_with("AUTH") {
                Err(Error::Auth(format!("AllDebrid {code}: {msg}")))
            } else {
                Err(Error::remote(format!("AllDebrid {code}: {msg}")))
            }
        }
    }
}

pub struct AllDebrid {
    name: String,
    api: Api,
    /// Magnet file trees, cached (they don't change once ready).
    trees: Cache<u64, Arc<Value>>,
}

impl AllDebrid {
    pub fn new(name: String, key: String, client: reqwest::Client) -> Self {
        Self {
            name,
            api: Api { key, client },
            trees: Cache::builder()
                .time_to_live(Duration::from_secs(600))
                .max_capacity(256)
                .build(),
        }
    }

    async fn magnet_tree(&self, id: u64) -> Result<Arc<Value>> {
        let api = self.api.clone();
        self.trees
            .try_get_with(id, async move {
                let data = api
                    .call(
                        reqwest::Method::POST,
                        "/v4/magnet/files",
                        &[("id[]", id.to_string())],
                    )
                    .await?;
                let m = data["magnets"]
                    .as_array()
                    .and_then(|a| a.first())
                    .cloned()
                    .ok_or_else(|| Error::remote("magnet not found"))?;
                if let Some(err) = m.get("error") {
                    return Err(Error::remote(err.to_string()));
                }
                Ok(Arc::new(m["files"].clone()))
            })
            .await
            .map_err(|e: Arc<Error>| Error::remote(e.to_string()))
    }

    fn links_to_entries(v: &Value) -> Vec<RemoteEntry> {
        v["links"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|l| {
                        Some(RemoteEntry {
                            id: format!("l:{}", l["link"].as_str()?),
                            name: l["filename"].as_str()?.to_string(),
                            is_dir: false,
                            size: l["size"].as_u64().unwrap_or(0),
                            modified: l["date"].as_i64().and_then(from_unix),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

#[async_trait]
impl Provider for AllDebrid {
    fn name(&self) -> &str {
        &self.name
    }

    async fn list(&self, dir_id: &str) -> Result<Vec<RemoteEntry>> {
        match dir_id {
            "" => Ok(vec![
                RemoteEntry::dir("magnets", "Magnets"),
                RemoteEntry::dir("links", "Saved Links"),
                RemoteEntry::dir("history", "History"),
            ]),
            "magnets" => {
                let data = self
                    .api
                    .call(
                        reqwest::Method::POST,
                        "/v4.1/magnet/status",
                        &[("status", "ready".into())],
                    )
                    .await?;
                // v4.1 returns an array; older responses an id-keyed object.
                let list: Vec<Value> = match &data["magnets"] {
                    Value::Array(a) => a.clone(),
                    Value::Object(o) => o.values().cloned().collect(),
                    _ => vec![],
                };
                Ok(list
                    .iter()
                    .filter(|m| m["statusCode"].as_i64().unwrap_or(4) == 4)
                    .filter_map(|m| {
                        Some(RemoteEntry {
                            id: format!("m:{}:", m["id"].as_u64()?),
                            name: m["filename"].as_str()?.to_string(),
                            is_dir: true,
                            size: m["size"].as_u64().unwrap_or(0),
                            modified: m["completionDate"].as_i64().and_then(from_unix),
                        })
                    })
                    .collect())
            }
            "links" => {
                let data = self
                    .api
                    .call(reqwest::Method::GET, "/v4/user/links", &[])
                    .await?;
                Ok(Self::links_to_entries(&data))
            }
            "history" => {
                let data = self
                    .api
                    .call(reqwest::Method::GET, "/v4/user/history", &[])
                    .await?;
                Ok(Self::links_to_entries(&data))
            }
            id if id.starts_with("m:") => {
                // m:<magnet id>:<index path, e.g. "0/3">
                let rest = &id[2..];
                let (mid, sub) = rest.split_once(':').unwrap_or((rest, ""));
                let mid: u64 = mid.parse().map_err(|_| Error::NotFound(id.into()))?;
                let tree = self.magnet_tree(mid).await?;
                let mut node: &Value = &tree;
                for idx in sub.split('/').filter(|s| !s.is_empty()) {
                    let i: usize = idx.parse().map_err(|_| Error::NotFound(id.into()))?;
                    node = node
                        .get(i)
                        .and_then(|n| n.get("e"))
                        .ok_or_else(|| Error::NotFound(id.into()))?;
                }
                let items = node.as_array().cloned().unwrap_or_default();
                Ok(items
                    .iter()
                    .enumerate()
                    .filter_map(|(i, n)| {
                        let name = n["n"].as_str()?.to_string();
                        if n.get("e").is_some() {
                            let child = if sub.is_empty() {
                                i.to_string()
                            } else {
                                format!("{sub}/{i}")
                            };
                            Some(RemoteEntry::dir(format!("m:{mid}:{child}"), name))
                        } else {
                            Some(RemoteEntry {
                                id: format!("l:{}", n["l"].as_str()?),
                                name,
                                is_dir: false,
                                size: n["s"].as_u64().unwrap_or(0),
                                modified: None,
                            })
                        }
                    })
                    .collect())
            }
            other => Err(Error::NotFound(other.into())),
        }
    }

    fn backing(&self, file: &RemoteEntry) -> Result<Backing> {
        let link = file
            .id
            .strip_prefix("l:")
            .ok_or_else(|| Error::NotFound(file.id.clone()))?
            .to_string();
        Ok(Backing::Http(Arc::new(Unlock {
            api: self.api.clone(),
            link,
        })))
    }
}

struct Unlock {
    api: Api,
    link: String,
}

#[async_trait]
impl Resolver for Unlock {
    async fn resolve(&self) -> Result<Resolved> {
        let data = self
            .api
            .call(
                reqwest::Method::POST,
                "/v4/link/unlock",
                &[("link", self.link.clone())],
            )
            .await?;
        let mut url = data["link"].as_str().unwrap_or("").to_string();
        if url.is_empty() {
            // Some hosts generate the file first: poll /link/delayed.
            let delayed = data["delayed"]
                .as_u64()
                .ok_or_else(|| Error::remote("AllDebrid returned no download link"))?;
            for _ in 0..60 {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let d = self
                    .api
                    .call(
                        reqwest::Method::POST,
                        "/v4/link/delayed",
                        &[("id", delayed.to_string())],
                    )
                    .await?;
                match d["status"].as_i64() {
                    Some(2) => {
                        url = d["link"].as_str().unwrap_or("").to_string();
                        break;
                    }
                    Some(3) => return Err(Error::remote("AllDebrid could not generate the link")),
                    _ => {}
                }
            }
            if url.is_empty() {
                return Err(Error::remote("AllDebrid delayed link timed out"));
            }
        }
        Ok(Resolved {
            url,
            headers: vec![],
            valid_for: Some(Duration::from_secs(3 * 3600)),
        })
    }
}
