use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// How archive files (zip / 7z / rar) appear in the tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ArchiveMode {
    /// `Movie.zip` is shown as a folder you can double-click into.
    /// The original archive file stays reachable under `\.raw\...`.
    #[default]
    Folder,
    /// Archives are plain files (archive browsing disabled).
    File,
    /// Both: `Movie.zip` (file) and `Movie.zip (contents)` (folder).
    Both,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Drive letter (`M:`) or empty folder path to mount at.
    pub mount_point: String,
    pub volume_label: String,
    /// Present as a network drive (Explorer is gentler with thumbnails and
    /// previews on network drives).
    pub network_drive: bool,
    /// Set FILE_ATTRIBUTE_OFFLINE on remote files, which stops Explorer
    /// generating thumbnails (each thumbnail = remote reads).
    pub mark_offline: bool,
    pub archive_mode: ArchiveMode,
    /// In-memory block cache size.
    pub cache_memory_mb: u64,
    /// Size of each ranged HTTP request / cache block.
    pub block_size_kb: u64,
    /// Blocks fetched ahead when a file is read sequentially (streaming).
    pub readahead_blocks: u32,
    /// Max simultaneous HTTP range requests.
    pub max_connections: usize,
    /// How long directory listings are cached.
    pub dir_cache_secs: u64,
    /// WinFsp dispatcher threads.
    pub threads: u32,
    /// Tray app: mount as soon as it starts.
    pub mount_on_startup: bool,
    #[serde(rename = "provider")]
    pub providers: Vec<ProviderConfig>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mount_point: "M:".into(),
            volume_label: "CloudMount".into(),
            network_drive: true,
            mark_offline: false,
            archive_mode: ArchiveMode::Folder,
            cache_memory_mb: 512,
            block_size_kb: 2048,
            readahead_blocks: 6,
            max_connections: 12,
            dir_cache_secs: 60,
            threads: 16,
            mount_on_startup: true,
            providers: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ProviderConfig {
    Alldebrid {
        name: Option<String>,
        api_key: String,
    },
    Gdrive {
        name: Option<String>,
        /// OAuth "Desktop app" client from Google Cloud Console.
        client_id: String,
        client_secret: String,
    },
    Github {
        name: Option<String>,
        /// Personal access token (optional; without it only `repos` are shown
        /// and rate limits are 60 req/hour).
        token: Option<String>,
        /// Extra repositories to show, as `owner/repo`.
        #[serde(default)]
        repos: Vec<String>,
    },
    /// A local folder — handy for testing archive browsing.
    Local { name: Option<String>, path: PathBuf },
}

impl ProviderConfig {
    pub fn display_name(&self) -> String {
        match self {
            ProviderConfig::Alldebrid { name, .. } => name.clone().unwrap_or("AllDebrid".into()),
            ProviderConfig::Gdrive { name, .. } => name.clone().unwrap_or("Google Drive".into()),
            ProviderConfig::Github { name, .. } => name.clone().unwrap_or("GitHub".into()),
            ProviderConfig::Local { name, path } => name.clone().unwrap_or_else(|| {
                path.file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or("Local".into())
            }),
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("reading {}: {e}", path.display()))?;
        Ok(toml::from_str(&text)?)
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = toml::to_string_pretty(self)?;
        // Write-then-rename so a crash never leaves a half-written config.
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Problems that would stop the drive mounting or a provider working.
    pub fn validate(&self) -> Vec<String> {
        let mut errs = Vec::new();
        let mp = self.mount_point.trim();
        let is_letter =
            mp.len() == 2 && mp.as_bytes()[0].is_ascii_alphabetic() && mp.as_bytes()[1] == b':';
        if !is_letter && !(mp.len() > 3 && (mp.contains('\\') || mp.contains('/'))) {
            errs.push(format!(
                "Mount point \"{mp}\" should be a drive letter like M: or an empty folder path"
            ));
        }
        if self.block_size_kb < 64 || self.block_size_kb > 65536 {
            errs.push("Block size must be between 64 KB and 64 MB".into());
        }
        if self.cache_memory_mb < 16 {
            errs.push("Cache must be at least 16 MB".into());
        }
        if self.max_connections == 0 || self.threads == 0 {
            errs.push("Connections and threads must be at least 1".into());
        }
        let mut names = std::collections::HashSet::new();
        for p in &self.providers {
            let name = p.display_name();
            if !names.insert(name.to_lowercase()) {
                errs.push(format!(
                    "Two accounts are called \"{name}\" — give each a unique name"
                ));
            }
            match p {
                ProviderConfig::Alldebrid { api_key, .. } if api_key.trim().is_empty() => {
                    errs.push(format!("{name}: API key is missing"))
                }
                ProviderConfig::Gdrive {
                    client_id,
                    client_secret,
                    ..
                } if client_id.trim().is_empty() || client_secret.trim().is_empty() => {
                    errs.push(format!("{name}: client ID and client secret are required"))
                }
                ProviderConfig::Local { path, .. } if !path.is_dir() => {
                    errs.push(format!("{name}: folder {} does not exist", path.display()))
                }
                _ => {}
            }
        }
        errs
    }

    pub fn default_path() -> PathBuf {
        config_dir().join("config.toml")
    }
}

/// `%APPDATA%\cloudmount` on Windows, `$XDG_CONFIG_HOME/cloudmount` or
/// `~/.config/cloudmount` elsewhere.
pub fn config_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("CLOUDMOUNT_HOME") {
        return PathBuf::from(p);
    }
    #[cfg(windows)]
    if let Some(p) = std::env::var_os("APPDATA") {
        return PathBuf::from(p).join("cloudmount");
    }
    if let Some(p) = std::env::var_os("XDG_CONFIG_HOME") {
        return PathBuf::from(p).join("cloudmount");
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .unwrap_or_else(|| ".".into());
    PathBuf::from(home).join(".config").join("cloudmount")
}

pub const SAMPLE_CONFIG: &str = r#"# CloudMount configuration
mount_point = "M:"
volume_label = "CloudMount"
network_drive = true       # Explorer treats it like a mapped network share
mark_offline = false       # true = no thumbnails for remote files (saves bandwidth)
archive_mode = "folder"    # folder | file | both
cache_memory_mb = 512
block_size_kb = 2048
readahead_blocks = 6       # 6 x 2 MiB ahead while streaming video
max_connections = 12
dir_cache_secs = 60
threads = 16

[[provider]]
type = "alldebrid"
name = "AllDebrid"
api_key = "YOUR_ALLDEBRID_API_KEY"

[[provider]]
type = "gdrive"
name = "Google Drive"
client_id = "YOUR_CLIENT_ID.apps.googleusercontent.com"
client_secret = "YOUR_CLIENT_SECRET"

[[provider]]
type = "github"
name = "GitHub"
token = "ghp_..."          # optional
repos = ["rust-lang/rust"] # extra repos to show
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_parses_and_round_trips() {
        let cfg: Config = toml::from_str(SAMPLE_CONFIG).unwrap();
        assert_eq!(cfg.providers.len(), 3);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.toml");
        cfg.save(&path).unwrap();
        let back = Config::load(&path).unwrap();
        assert_eq!(back.providers.len(), 3);
        assert_eq!(back.providers[2].display_name(), "GitHub");
        // JSON (used by the tray UI) round-trips too.
        let json = serde_json::to_string(&back).unwrap();
        let again: Config = serde_json::from_str(&json).unwrap();
        assert_eq!(again.mount_point, "M:");
    }

    #[test]
    fn validation() {
        let mut cfg: Config = toml::from_str(SAMPLE_CONFIG).unwrap();
        assert!(cfg.validate().is_empty(), "{:?}", cfg.validate());
        cfg.mount_point = "MM".into();
        cfg.providers.push(ProviderConfig::Alldebrid {
            name: Some("alldebrid".into()),
            api_key: " ".into(),
        });
        let errs = cfg.validate();
        assert_eq!(errs.len(), 3, "{errs:?}");
    }
}
