//! The virtual tree that the mount (or CLI) walks.
//!
//! ```text
//! \                          root: one folder per configured provider
//! \AllDebrid\Magnets\...     provider directories (listing cached)
//! \...\Movie.zip\            archive shown as a folder (index built lazily)
//! \...\Movie.zip\a\b.mkv     archive member (direct range or spooled)
//! \.raw\...                  same tree, but the final component is always
//!                            the raw file (copy the original .zip, unrar).
//! ```

use crate::archive::{ArchiveIndex, ArchiveKind, volume_set};
use crate::config::{ArchiveMode, Config};
use crate::engine::{Engine, EngineOptions, HttpFile, RemoteSource};
use crate::error::{Error, Result};
use crate::providers::{self, Backing, Provider, RemoteEntry};
use crate::source::{LocalFile, Source};
use crate::util::{NameDeduper, key_hash};
use moka::sync::Cache;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

pub const RAW_DIR: &str = ".raw";

#[derive(Clone, Debug)]
pub struct Meta {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub hidden: bool,
    /// Bytes come from the network (as opposed to synthetic folders).
    pub remote: bool,
}

impl Meta {
    fn dir(name: impl Into<String>) -> Self {
        Meta {
            name: name.into(),
            is_dir: true,
            size: 0,
            modified: None,
            hidden: false,
            remote: false,
        }
    }
}

#[derive(Clone)]
pub enum FileRef {
    Remote { prov: usize, entry: RemoteEntry },
    Member { arch: Arc<ArchiveIndex>, idx: usize },
}

impl FileRef {
    fn key(&self) -> String {
        match self {
            FileRef::Remote { prov, entry } => format!("p{prov}:{}", entry.id),
            FileRef::Member { arch, idx } => format!("{}!{idx}", arch.key),
        }
    }
}

#[derive(Clone)]
pub enum Node {
    Root,
    RawRoot,
    ProviderRoot {
        prov: usize,
        name: String,
    },
    Dir {
        prov: usize,
        entry: RemoteEntry,
        meta: Meta,
    },
    File {
        file: FileRef,
        meta: Meta,
    },
    /// An archive presented as a folder. The index is loaded on first use.
    ArchiveRoot {
        file: FileRef,
        volumes: Vec<FileRef>,
        kind: ArchiveKind,
        /// Logical path of the raw archive file (for `\.raw\` loopback).
        raw_path: String,
        meta: Meta,
    },
    ArchiveDir {
        arch: Arc<ArchiveIndex>,
        inner: String,
        meta: Meta,
    },
}

impl Node {
    pub fn meta(&self) -> Meta {
        match self {
            Node::Root => Meta::dir(""),
            Node::RawRoot => Meta {
                hidden: true,
                ..Meta::dir(RAW_DIR)
            },
            Node::ProviderRoot { name, .. } => Meta::dir(name.clone()),
            Node::Dir { meta, .. }
            | Node::File { meta, .. }
            | Node::ArchiveRoot { meta, .. }
            | Node::ArchiveDir { meta, .. } => meta.clone(),
        }
    }
    pub fn is_dir(&self) -> bool {
        !matches!(self, Node::File { .. })
    }
}

pub struct VfsOptions {
    pub archive_mode: ArchiveMode,
    pub dir_cache: Duration,
    /// Where the drive is mounted (`M:\`), enabling unrar loopback reads.
    pub loopback_root: Option<PathBuf>,
}

pub struct Vfs {
    engine: Arc<Engine>,
    providers: Vec<Arc<dyn Provider>>,
    listings: Cache<String, Arc<Vec<Node>>>,
    http_files: Cache<String, Arc<HttpFile>>,
    archives: Cache<String, Arc<ArchiveIndex>>,
    opts: VfsOptions,
}

/// Something listed in a directory, before presentation rules apply.
enum Item {
    Dir(Node),
    File {
        name: String,
        size: u64,
        modified: Option<SystemTime>,
        file: FileRef,
    },
}

impl Vfs {
    pub fn from_config(cfg: &Config, loopback_root: Option<PathBuf>) -> anyhow::Result<Arc<Self>> {
        let engine = Engine::new(EngineOptions {
            block_size: cfg.block_size_kb * 1024,
            cache_bytes: cfg.cache_memory_mb * 1024 * 1024,
            readahead: cfg.readahead_blocks,
            max_connections: cfg.max_connections,
        })?;
        let providers = cfg
            .providers
            .iter()
            .map(|p| providers::build(p, engine.client.clone()))
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(Self::new(
            engine,
            providers,
            VfsOptions {
                archive_mode: cfg.archive_mode,
                dir_cache: Duration::from_secs(cfg.dir_cache_secs),
                loopback_root,
            },
        ))
    }

    pub fn new(
        engine: Arc<Engine>,
        providers: Vec<Arc<dyn Provider>>,
        opts: VfsOptions,
    ) -> Arc<Self> {
        Arc::new(Self {
            engine,
            providers,
            listings: Cache::builder()
                .time_to_live(opts.dir_cache)
                .max_capacity(4096)
                .build(),
            http_files: Cache::builder()
                .time_to_idle(Duration::from_secs(3600))
                .max_capacity(4096)
                .build(),
            archives: Cache::builder()
                .time_to_idle(Duration::from_secs(1800))
                .max_capacity(64)
                .build(),
            opts,
        })
    }

    pub fn engine(&self) -> &Arc<Engine> {
        &self.engine
    }

    /// Drop cached listings (e.g. after adding a magnet).
    pub fn refresh(&self) {
        self.listings.invalidate_all();
    }

    /// Resolve a path like `\AllDebrid\Magnets\X\movie.zip\a.mkv`.
    /// Returns the node and whether it was reached through `\.raw`.
    pub fn lookup(&self, path: &str) -> Result<(Node, bool)> {
        let comps: Vec<&str> = path.split(['\\', '/']).filter(|c| !c.is_empty()).collect();
        let (mut node, raw, start) = match comps.first() {
            Some(c) if c.eq_ignore_ascii_case(RAW_DIR) => (Node::RawRoot, true, 1),
            _ => (Node::Root, false, 0),
        };
        let mut logical = String::new();
        let n = comps.len();
        for (i, comp) in comps.iter().enumerate().skip(start) {
            let mode = if raw && i == n - 1 {
                ArchiveMode::File
            } else {
                self.opts.archive_mode
            };
            let kids = self.children(&node, &logical, mode)?;
            node = kids
                .iter()
                .find(|k| k.meta().name.eq_ignore_ascii_case(comp))
                .cloned()
                .ok_or_else(|| Error::NotFound(path.to_string()))?;
            logical.push('\\');
            logical.push_str(&node.meta().name);
        }
        Ok((node, raw))
    }

    /// List a directory found via `lookup(path)`.
    pub fn list(&self, path: &str) -> Result<Vec<Node>> {
        let (node, raw) = self.lookup(path)?;
        if !node.is_dir() {
            return Err(Error::NotADirectory(path.into()));
        }
        let logical = logical_path(path);
        let mode = if raw {
            ArchiveMode::File
        } else {
            self.opts.archive_mode
        };
        let mut kids = (*self.children(&node, &logical, mode)?).clone();
        if matches!(node, Node::Root) && self.opts.archive_mode != ArchiveMode::File {
            kids.push(Node::RawRoot);
        }
        Ok(kids)
    }

    /// Open a file node for random-access reading.
    pub fn open(&self, node: &Node) -> Result<Source> {
        match node {
            Node::File { file, .. } => self.open_file(file),
            other => Err(Error::IsADirectory(other.meta().name)),
        }
    }

    fn open_file(&self, file: &FileRef) -> Result<Source> {
        match file {
            FileRef::Member { arch, idx } => arch.open_entry(*idx),
            FileRef::Remote { prov, entry } => match self.providers[*prov].backing(entry)? {
                Backing::Local(p) => Ok(Arc::new(LocalFile::open(&p)?)),
                Backing::Http(resolver) => {
                    let key = file.key();
                    let size = entry.size;
                    let hf = self.http_files.get_with(key.clone(), || {
                        Arc::new(HttpFile::new(key_hash(&key), size, resolver))
                    });
                    Ok(Arc::new(RemoteSource::new(self.engine.clone(), hf)))
                }
            },
        }
    }

    fn children(&self, node: &Node, logical: &str, mode: ArchiveMode) -> Result<Arc<Vec<Node>>> {
        if let Node::File { meta, .. } = node {
            return Err(Error::NotADirectory(meta.name.clone()));
        }
        let cache_key = format!("{mode:?}|{}", logical.to_lowercase());
        if let Some(v) = self.listings.get(&cache_key) {
            return Ok(v);
        }
        let items = self.raw_children(node)?;
        let nodes = Arc::new(self.present(items, logical, mode));
        self.listings.insert(cache_key, nodes.clone());
        Ok(nodes)
    }

    fn raw_children(&self, node: &Node) -> Result<Vec<Item>> {
        Ok(match node {
            Node::Root | Node::RawRoot => {
                let mut d = NameDeduper::new();
                self.providers
                    .iter()
                    .enumerate()
                    .map(|(prov, p)| {
                        Item::Dir(Node::ProviderRoot {
                            prov,
                            name: d.unique(p.name()),
                        })
                    })
                    .collect()
            }
            Node::ProviderRoot { prov, .. } => self.remote_items(*prov, "")?,
            Node::Dir { prov, entry, .. } => self.remote_items(*prov, &entry.id)?,
            Node::ArchiveRoot {
                file,
                volumes,
                kind,
                raw_path,
                ..
            } => {
                let arch = self.archive_index(file, volumes, *kind, raw_path)?;
                member_items(&arch, "")
            }
            Node::ArchiveDir { arch, inner, .. } => member_items(arch, inner),
            Node::File { .. } => unreachable!(),
        })
    }

    fn remote_items(&self, prov: usize, dir_id: &str) -> Result<Vec<Item>> {
        let p = self.providers[prov].clone();
        let entries = self.engine.block_on(p.list(dir_id))?;
        Ok(entries
            .into_iter()
            .map(|e| {
                if e.is_dir {
                    let meta = Meta {
                        modified: e.modified,
                        ..Meta::dir(e.name.clone())
                    };
                    Item::Dir(Node::Dir {
                        prov,
                        entry: e,
                        meta,
                    })
                } else {
                    Item::File {
                        name: e.name.clone(),
                        size: e.size,
                        modified: e.modified,
                        file: FileRef::Remote { prov, entry: e },
                    }
                }
            })
            .collect())
    }

    /// Apply naming (sanitise + de-duplicate) and the archive presentation mode.
    fn present(&self, items: Vec<Item>, logical: &str, mode: ArchiveMode) -> Vec<Node> {
        let mut dedup = NameDeduper::new();
        let mut out = Vec::with_capacity(items.len());
        // Names of sibling files, for multi-volume RAR discovery.
        let file_names: Vec<String> = items
            .iter()
            .filter_map(|i| match i {
                Item::File { name, .. } => Some(name.clone()),
                _ => None,
            })
            .collect();
        let find_file = |name: &str| {
            items.iter().find_map(|i| match i {
                Item::File { name: n, file, .. } if n == name => Some(file.clone()),
                _ => None,
            })
        };

        for item in &items {
            match item {
                Item::Dir(node) => {
                    let mut node = node.clone();
                    let unique = dedup.unique(&node.meta().name);
                    rename(&mut node, unique);
                    out.push(node);
                }
                Item::File {
                    name,
                    size,
                    modified,
                    file,
                } => {
                    let shown = dedup.unique(name);
                    let meta = Meta {
                        name: shown.clone(),
                        is_dir: false,
                        size: *size,
                        modified: *modified,
                        hidden: false,
                        remote: true,
                    };
                    let kind = ArchiveKind::from_name(name);
                    let as_folder = kind.is_some() && mode != ArchiveMode::File;
                    if !as_folder || mode == ArchiveMode::Both {
                        out.push(Node::File {
                            file: file.clone(),
                            meta: meta.clone(),
                        });
                    }
                    if let (true, Some(kind)) = (as_folder, kind) {
                        let volumes = if kind == ArchiveKind::Rar {
                            volume_set(name, &file_names)
                                .iter()
                                .filter_map(|v| find_file(v))
                                .collect()
                        } else {
                            vec![file.clone()]
                        };
                        let folder_name = if mode == ArchiveMode::Both {
                            dedup.unique(&format!("{shown} (contents)"))
                        } else {
                            shown.clone()
                        };
                        out.push(Node::ArchiveRoot {
                            file: file.clone(),
                            volumes,
                            kind,
                            raw_path: format!("{logical}\\{shown}"),
                            meta: Meta {
                                name: folder_name,
                                is_dir: true,
                                size: 0,
                                ..meta
                            },
                        });
                    }
                }
            }
        }
        out
    }

    fn archive_index(
        &self,
        file: &FileRef,
        volumes: &[FileRef],
        kind: ArchiveKind,
        raw_path: &str,
    ) -> Result<Arc<ArchiveIndex>> {
        let key = file.key();
        if let Some(a) = self.archives.get(&key) {
            return Ok(a);
        }
        let sources = volumes
            .iter()
            .map(|v| self.open_file(v))
            .collect::<Result<Vec<_>>>()?;
        let loopback = self
            .opts
            .loopback_root
            .as_ref()
            .map(|root| root.join(RAW_DIR).join(raw_path.trim_start_matches('\\')));
        let arch = Arc::new(ArchiveIndex::open(kind, key.clone(), sources, loopback)?);
        self.archives.insert(key, arch.clone());
        Ok(arch)
    }
}

fn member_items(arch: &Arc<ArchiveIndex>, inner: &str) -> Vec<Item> {
    arch.list(inner)
        .unwrap_or(&[])
        .iter()
        .map(|&idx| {
            let e = arch.entry(idx);
            if e.is_dir {
                Item::Dir(Node::ArchiveDir {
                    arch: arch.clone(),
                    inner: e.path.clone(),
                    meta: Meta {
                        modified: e.modified,
                        ..Meta::dir(e.name.clone())
                    },
                })
            } else {
                Item::File {
                    name: e.name.clone(),
                    size: e.size,
                    modified: e.modified,
                    file: FileRef::Member {
                        arch: arch.clone(),
                        idx,
                    },
                }
            }
        })
        .collect()
}

fn rename(node: &mut Node, name: String) {
    match node {
        Node::ProviderRoot { name: n, .. } => *n = name,
        Node::Dir { meta, .. }
        | Node::File { meta, .. }
        | Node::ArchiveRoot { meta, .. }
        | Node::ArchiveDir { meta, .. } => meta.name = name,
        Node::Root | Node::RawRoot => {}
    }
}

/// Logical path (without the `\.raw` prefix), normalised to `\a\b`.
fn logical_path(path: &str) -> String {
    let mut comps: Vec<&str> = path.split(['\\', '/']).filter(|c| !c.is_empty()).collect();
    if comps
        .first()
        .is_some_and(|c| c.eq_ignore_ascii_case(RAW_DIR))
    {
        comps.remove(0);
    }
    comps.iter().map(|c| format!("\\{c}")).collect()
}
