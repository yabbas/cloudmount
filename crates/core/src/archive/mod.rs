//! Archive browsing without downloading the archive.
//!
//! Building an index reads only the archive's directory structures (ZIP
//! central directory at the end of the file, 7z header, RAR block headers),
//! via range reads. Opening a member then reads only that member's bytes:
//!
//! * stored (uncompressed) members → a direct, seekable byte range
//!   ([`Segmented`]), even across multi-volume RAR parts. Ideal for video.
//! * compressed members → a background decoder [`Spool`] that only pulls the
//!   member's compressed bytes.

mod rar;
mod sevenz;
mod zip;

use crate::error::{Error, Result};
use crate::source::{Segmented, Source};
use crate::spool::Spool;
use crate::util::ext_lower;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveKind {
    Zip,
    SevenZ,
    Rar,
}

impl ArchiveKind {
    /// Detect by file name. For multi-volume RAR sets only the first volume
    /// counts as an archive (`x.part1.rar` / `x.rar`), later parts are files.
    pub fn from_name(name: &str) -> Option<Self> {
        let lower = name.to_ascii_lowercase();
        match ext_lower(&lower).as_str() {
            "zip" => Some(ArchiveKind::Zip),
            "7z" => Some(ArchiveKind::SevenZ),
            "rar" => match rar::part_number(&lower) {
                Some(n) if n > 1 => None,
                _ => Some(ArchiveKind::Rar),
            },
            _ => None,
        }
    }
}

/// Where a member's bytes live.
#[derive(Debug, Clone)]
pub(crate) enum Loc {
    Dir,
    /// Uncompressed: concatenation of (volume index, offset, len).
    Direct(Vec<(usize, u64, u64)>),
    /// Stored ZIP member whose data offset is resolved lazily from its local
    /// header (avoids one request per member while listing).
    ZipStored {
        header_start: u64,
        len: u64,
    },
    ZipCompressed {
        index: usize,
    },
    SevenZ {
        index: usize,
        block: usize,
    },
    /// Compressed RAR member: needs the unrar library (Windows build) which
    /// reads the archive through the mounted drive itself.
    RarCompressed {
        name_in_archive: String,
    },
    Unsupported(String),
}

#[derive(Debug, Clone)]
pub struct Entry {
    /// Normalised path inside the archive, `/`-separated, no leading slash.
    pub path: String,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub(crate) loc: Loc,
}

impl Entry {
    /// True when reads go straight to the remote bytes (seekable streaming).
    pub fn is_direct(&self) -> bool {
        matches!(self.loc, Loc::Direct(_) | Loc::ZipStored { .. })
    }
    pub fn unsupported_reason(&self) -> Option<&str> {
        match &self.loc {
            Loc::Unsupported(r) => Some(r),
            _ => None,
        }
    }
}

pub(crate) enum Backend {
    Zip,
    SevenZ(Arc<sevenz_rust2::Archive>),
    Rar,
}

pub struct ArchiveIndex {
    pub kind: ArchiveKind,
    pub key: String,
    entries: Vec<Entry>,
    children: HashMap<String, Vec<usize>>,
    by_path: HashMap<String, usize>,
    volumes: Vec<Source>,
    backend: Backend,
    /// Path of the raw archive as seen through the mounted drive (used by
    /// unrar for compressed RAR members).
    pub loopback_path: Option<PathBuf>,
    spools: Mutex<HashMap<usize, std::sync::Weak<Spool>>>,
}

impl ArchiveIndex {
    /// Read the archive's directory. `volumes[0]` is the archive itself;
    /// further volumes are only used for multi-volume RAR sets.
    pub fn open(
        kind: ArchiveKind,
        key: String,
        volumes: Vec<Source>,
        loopback_path: Option<PathBuf>,
    ) -> Result<Self> {
        let first = volumes
            .first()
            .cloned()
            .ok_or_else(|| Error::archive("no volumes"))?;
        let (raw, backend) = match kind {
            ArchiveKind::Zip => (zip::list(&first)?, Backend::Zip),
            ArchiveKind::SevenZ => {
                let (entries, archive) = sevenz::list(&first)?;
                (entries, Backend::SevenZ(archive))
            }
            ArchiveKind::Rar => (rar::list(&volumes)?, Backend::Rar),
        };
        Ok(Self::build(kind, key, raw, volumes, backend, loopback_path))
    }

    fn build(
        kind: ArchiveKind,
        key: String,
        raw: Vec<Entry>,
        volumes: Vec<Source>,
        backend: Backend,
        loopback_path: Option<PathBuf>,
    ) -> Self {
        let mut entries: Vec<Entry> = Vec::new();
        let mut by_path: HashMap<String, usize> = HashMap::new();

        fn ensure_dirs(path: &str, entries: &mut Vec<Entry>, by_path: &mut HashMap<String, usize>) {
            let mut acc = String::new();
            let parts: Vec<&str> = path.split('/').collect();
            for part in &parts[..parts.len().saturating_sub(1)] {
                if !acc.is_empty() {
                    acc.push('/');
                }
                acc.push_str(part);
                let k = acc.to_lowercase();
                if let std::collections::hash_map::Entry::Vacant(e) = by_path.entry(k) {
                    e.insert(entries.len());
                    entries.push(Entry {
                        path: acc.clone(),
                        name: part.to_string(),
                        is_dir: true,
                        size: 0,
                        modified: None,
                        loc: Loc::Dir,
                    });
                }
            }
        }

        for e in raw {
            if e.path.is_empty() {
                continue;
            }
            ensure_dirs(&e.path, &mut entries, &mut by_path);
            let k = e.path.to_lowercase();
            match by_path.get(&k) {
                // Explicit directory record after an implied one: keep metadata.
                Some(&i) if e.is_dir => {
                    if entries[i].modified.is_none() {
                        entries[i].modified = e.modified;
                    }
                }
                // Duplicate file name (e.g. updated member): last one wins.
                Some(&i) => entries[i] = e,
                None => {
                    by_path.insert(k, entries.len());
                    entries.push(e);
                }
            }
        }

        let mut children: HashMap<String, Vec<usize>> = HashMap::new();
        children.entry(String::new()).or_default();
        for (i, e) in entries.iter().enumerate() {
            let parent = match e.path.rfind('/') {
                Some(p) => e.path[..p].to_lowercase(),
                None => String::new(),
            };
            children.entry(parent).or_default().push(i);
            if e.is_dir {
                children.entry(e.path.to_lowercase()).or_default();
            }
        }

        ArchiveIndex {
            kind,
            key,
            entries,
            children,
            by_path,
            volumes,
            backend,
            loopback_path,
            spools: Mutex::new(HashMap::new()),
        }
    }

    pub fn entry(&self, idx: usize) -> &Entry {
        &self.entries[idx]
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Children of a directory inside the archive (`""` = archive root).
    pub fn list(&self, dir: &str) -> Option<&[usize]> {
        self.children.get(&dir.to_lowercase()).map(|v| v.as_slice())
    }

    pub fn find(&self, path: &str) -> Option<usize> {
        self.by_path.get(&path.to_lowercase()).copied()
    }

    /// Open a member for random-access reading.
    pub fn open_entry(&self, idx: usize) -> Result<Source> {
        let e = &self.entries[idx];
        match &e.loc {
            Loc::Dir => Err(Error::IsADirectory(e.path.clone())),
            Loc::Unsupported(r) => Err(Error::Unsupported(format!("{}: {r}", e.path))),
            Loc::Direct(parts) => {
                let parts = parts
                    .iter()
                    .map(|(v, off, len)| {
                        let src =
                            self.volumes.get(*v).cloned().ok_or_else(|| {
                                Error::archive(format!("missing volume {}", v + 1))
                            })?;
                        Ok((src, *off, *len))
                    })
                    .collect::<Result<Vec<_>>>()?;
                Ok(Arc::new(Segmented::new(parts)))
            }
            Loc::ZipStored { header_start, len } => {
                let start = zip::data_start(&self.volumes[0], *header_start)?;
                Ok(Arc::new(Segmented::single(
                    self.volumes[0].clone(),
                    start,
                    *len,
                )))
            }
            _ => self.open_spooled(idx),
        }
    }

    fn open_spooled(&self, idx: usize) -> Result<Source> {
        let mut spools = self.spools.lock();
        if let Some(s) = spools.get(&idx).and_then(|w| w.upgrade()) {
            return Ok(s);
        }
        let e = &self.entries[idx];
        let src = self.volumes[0].clone();
        let name = e.name.clone();
        let spool = match (&e.loc, &self.backend) {
            (Loc::ZipCompressed { index }, Backend::Zip) => {
                let index = *index;
                Spool::start(e.size, name, move |w| zip::extract(src, index, w))?
            }
            (Loc::SevenZ { index, block }, Backend::SevenZ(archive)) => {
                let (index, block, archive) = (*index, *block, archive.clone());
                Spool::start(e.size, name, move |w| {
                    sevenz::extract(src, archive, block, index, w)
                })?
            }
            (Loc::RarCompressed { name_in_archive }, Backend::Rar) => {
                let path = self.loopback_path.clone().ok_or_else(|| {
                    Error::Unsupported(
                        "compressed RAR members can only be extracted through the mounted drive"
                            .into(),
                    )
                })?;
                let inner = name_in_archive.clone();
                Spool::start(e.size, name, move |w| rar::extract_unrar(&path, &inner, w))?
            }
            _ => return Err(Error::archive("inconsistent archive entry")),
        };
        spools.insert(idx, Arc::downgrade(&spool));
        Ok(spool)
    }
}

/// Normalise a member path: `\` → `/`, drop `.`/`..`/empty components.
pub(crate) fn normalize_path(p: &str) -> String {
    p.replace('\\', "/")
        .split('/')
        .filter(|c| !c.is_empty() && *c != "." && *c != "..")
        .map(crate::util::sanitize_name)
        .collect::<Vec<_>>()
        .join("/")
}

pub(crate) fn base_name(p: &str) -> String {
    p.rsplit('/').next().unwrap_or(p).to_string()
}

pub use rar::volume_set;
