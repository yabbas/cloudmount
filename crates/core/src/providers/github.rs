//! GitHub.
//!
//! Layout:
//! ```text
//! GitHub\<owner>\<repo>\
//!   Code (<default branch>)\...   repository tree, read via raw.githubusercontent.com
//!   Releases\<tag>\<asset files>  release assets (zips etc. are browsable too)
//! ```

use super::{Backing, Provider, RemoteEntry};
use crate::engine::{Resolved, Resolver};
use crate::error::{Error, Result};
use crate::util::parse_rfc3339;
use async_trait::async_trait;
use moka::future::Cache;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

const API: &str = "https://api.github.com";

#[derive(Clone)]
struct Gh {
    token: Option<String>,
    http: reqwest::Client,
    /// Same client, but never follows redirects (to capture asset URLs).
    no_redirect: reqwest::Client,
}

impl Gh {
    fn req(&self, client: &reqwest::Client, url: &str) -> reqwest::RequestBuilder {
        self.req_accept(client, url, "application/vnd.github+json")
    }

    fn req_accept(
        &self,
        client: &reqwest::Client,
        url: &str,
        accept: &str,
    ) -> reqwest::RequestBuilder {
        let mut r = client
            .get(url)
            .header("Accept", accept)
            .header("X-GitHub-Api-Version", "2022-11-28");
        if let Some(t) = &self.token {
            r = r.bearer_auth(t);
        }
        r
    }

    async fn get(&self, url: &str) -> Result<Value> {
        let resp = self.req(&self.http, url).send().await?;
        let status = resp.status();
        if status.as_u16() == 403 || status.as_u16() == 429 {
            return Err(Error::remote(
                "GitHub rate limit reached (add a token to the config)",
            ));
        }
        if !status.is_success() {
            return Err(Error::remote(format!("GitHub {status} for {url}")));
        }
        Ok(resp.json().await?)
    }

    async fn get_paged(&self, url: &str) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        for page in 1..=20 {
            let sep = if url.contains('?') { '&' } else { '?' };
            let v = self
                .get(&format!("{url}{sep}per_page=100&page={page}"))
                .await?;
            let arr = v.as_array().cloned().unwrap_or_default();
            let n = arr.len();
            out.extend(arr);
            if n < 100 {
                break;
            }
        }
        Ok(out)
    }
}

#[derive(Clone)]
struct Repo {
    full: String, // owner/repo
    default_branch: String,
}

pub struct GitHub {
    name: String,
    gh: Gh,
    extra: Vec<String>,
    repos: Cache<(), Arc<BTreeMap<String, Vec<Repo>>>>,
}

impl GitHub {
    pub fn new(
        name: String,
        token: Option<String>,
        extra: Vec<String>,
        http: reqwest::Client,
    ) -> anyhow::Result<Self> {
        let no_redirect = reqwest::Client::builder()
            .user_agent(concat!("cloudmount/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            name,
            gh: Gh {
                token: token.filter(|t| !t.is_empty()),
                http,
                no_redirect,
            },
            extra,
            repos: Cache::builder()
                .time_to_live(Duration::from_secs(300))
                .build(),
        })
    }

    async fn repo_map(&self) -> Result<Arc<BTreeMap<String, Vec<Repo>>>> {
        let gh = self.gh.clone();
        let extra = self.extra.clone();
        self.repos
            .try_get_with((), async move {
                let mut list: Vec<Repo> = Vec::new();
                if gh.token.is_some() {
                    for r in gh
                        .get_paged(&format!("{API}/user/repos?affiliation=owner,collaborator,organization_member&sort=pushed"))
                        .await?
                    {
                        if let (Some(f), Some(b)) = (r["full_name"].as_str(), r["default_branch"].as_str()) {
                            list.push(Repo { full: f.into(), default_branch: b.into() });
                        }
                    }
                }
                for full in &extra {
                    if list.iter().any(|r| r.full.eq_ignore_ascii_case(full)) {
                        continue;
                    }
                    match gh.get(&format!("{API}/repos/{full}")).await {
                        Ok(r) => list.push(Repo {
                            full: r["full_name"].as_str().unwrap_or(full).to_string(),
                            default_branch: r["default_branch"].as_str().unwrap_or("main").to_string(),
                        }),
                        Err(e) => tracing::warn!("GitHub repo {full}: {e}"),
                    }
                }
                let mut map: BTreeMap<String, Vec<Repo>> = BTreeMap::new();
                for r in list {
                    let owner = r.full.split('/').next().unwrap_or("").to_string();
                    map.entry(owner).or_default().push(r);
                }
                Ok(Arc::new(map))
            })
            .await
            .map_err(|e: Arc<Error>| Error::remote(e.to_string()))
    }
}

#[async_trait]
impl Provider for GitHub {
    fn name(&self) -> &str {
        &self.name
    }

    async fn list(&self, dir_id: &str) -> Result<Vec<RemoteEntry>> {
        let (kind, rest) = dir_id.split_once(':').unwrap_or((dir_id, ""));
        match kind {
            "" => {
                let map = self.repo_map().await?;
                Ok(map
                    .keys()
                    .map(|o| RemoteEntry::dir(format!("o:{o}"), o.clone()))
                    .collect())
            }
            "o" => {
                let map = self.repo_map().await?;
                Ok(map
                    .get(rest)
                    .into_iter()
                    .flatten()
                    .map(|r| {
                        let short = r.full.split('/').nth(1).unwrap_or(&r.full).to_string();
                        RemoteEntry::dir(format!("r:{}|{}", r.full, r.default_branch), short)
                    })
                    .collect())
            }
            "r" => {
                // r:owner/repo|branch
                let (full, branch) = rest
                    .split_once('|')
                    .ok_or_else(|| Error::NotFound(dir_id.into()))?;
                Ok(vec![
                    RemoteEntry::dir(
                        format!("t:{full}|{branch}|{branch}|"),
                        format!("Code ({branch})"),
                    ),
                    RemoteEntry::dir(format!("rels:{full}"), "Releases"),
                ])
            }
            "t" => {
                // t:owner/repo|ref|tree-ish|path-prefix
                let p: Vec<&str> = rest.splitn(4, '|').collect();
                let [full, gref, treeish, prefix] = p[..] else {
                    return Err(Error::NotFound(dir_id.into()));
                };
                let v = self
                    .gh
                    .get(&format!(
                        "{API}/repos/{full}/git/trees/{}",
                        urlencoding::encode(treeish)
                    ))
                    .await?;
                Ok(v["tree"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|e| {
                        let name = e["path"].as_str()?;
                        let path = format!("{prefix}{name}");
                        match e["type"].as_str()? {
                            "tree" => Some(RemoteEntry::dir(
                                format!("t:{full}|{gref}|{}|{path}/", e["sha"].as_str()?),
                                name,
                            )),
                            "blob" => Some(RemoteEntry {
                                id: format!("f:{full}|{gref}|{path}"),
                                name: name.to_string(),
                                is_dir: false,
                                size: e["size"].as_u64().unwrap_or(0),
                                modified: None,
                            }),
                            _ => None, // submodules
                        }
                    })
                    .collect())
            }
            "rels" => {
                let rels = self
                    .gh
                    .get_paged(&format!("{API}/repos/{rest}/releases"))
                    .await?;
                Ok(rels
                    .iter()
                    .filter_map(|r| {
                        let mut e = RemoteEntry::dir(
                            format!("rel:{rest}|{}", r["id"].as_u64()?),
                            r["tag_name"].as_str().or(r["name"].as_str())?,
                        );
                        e.modified = r["published_at"].as_str().and_then(parse_rfc3339);
                        Some(e)
                    })
                    .collect())
            }
            "rel" => {
                let (full, id) = rest
                    .split_once('|')
                    .ok_or_else(|| Error::NotFound(dir_id.into()))?;
                let assets = self
                    .gh
                    .get_paged(&format!("{API}/repos/{full}/releases/{id}/assets"))
                    .await?;
                Ok(assets
                    .iter()
                    .filter_map(|a| {
                        Some(RemoteEntry {
                            id: format!("a:{full}|{}", a["id"].as_u64()?),
                            name: a["name"].as_str()?.to_string(),
                            is_dir: false,
                            size: a["size"].as_u64().unwrap_or(0),
                            modified: a["updated_at"].as_str().and_then(parse_rfc3339),
                        })
                    })
                    .collect())
            }
            _ => Err(Error::NotFound(dir_id.into())),
        }
    }

    fn backing(&self, file: &RemoteEntry) -> Result<Backing> {
        let (kind, rest) = file
            .id
            .split_once(':')
            .ok_or_else(|| Error::NotFound(file.id.clone()))?;
        match kind {
            "f" => {
                let p: Vec<&str> = rest.splitn(3, '|').collect();
                let [full, gref, path] = p[..] else {
                    return Err(Error::NotFound(file.id.clone()));
                };
                let enc_path: Vec<String> = path
                    .split('/')
                    .map(|c| urlencoding::encode(c).into_owned())
                    .collect();
                let mut headers = vec![];
                if let Some(t) = &self.gh.token {
                    headers.push(("Authorization".to_string(), format!("token {t}")));
                }
                Ok(Backing::Http(Arc::new(super::StaticResolver(Resolved {
                    url: format!(
                        "https://raw.githubusercontent.com/{full}/{gref}/{}",
                        enc_path.join("/")
                    ),
                    headers,
                    valid_for: None,
                }))))
            }
            "a" => {
                let (full, id) = rest
                    .split_once('|')
                    .ok_or_else(|| Error::NotFound(file.id.clone()))?;
                Ok(Backing::Http(Arc::new(Asset {
                    gh: self.gh.clone(),
                    url: format!("{API}/repos/{full}/releases/assets/{id}"),
                })))
            }
            _ => Err(Error::NotFound(file.id.clone())),
        }
    }
}

/// Release assets redirect to a short-lived signed URL; capture it so range
/// requests go straight there (without leaking the token to the CDN).
struct Asset {
    gh: Gh,
    url: String,
}

#[async_trait]
impl Resolver for Asset {
    async fn resolve(&self) -> Result<Resolved> {
        let resp = self
            .gh
            .req_accept(&self.gh.no_redirect, &self.url, "application/octet-stream")
            .send()
            .await?;
        if resp.status().is_redirection() {
            let loc = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| Error::remote("GitHub asset redirect without location"))?;
            return Ok(Resolved {
                url: loc.to_string(),
                headers: vec![],
                valid_for: Some(Duration::from_secs(240)),
            });
        }
        Err(Error::remote(format!(
            "GitHub asset: unexpected {}",
            resp.status()
        )))
    }
}
