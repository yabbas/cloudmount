//! `cloudmount` — mount remote services as a Windows drive (WinFsp), plus
//! cross-platform commands to browse and copy through the same virtual tree.

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use cloudmount_core::config::{ProviderConfig, SAMPLE_CONFIG};
use cloudmount_core::providers::oauth::{GoogleAuth, DRIVE_SCOPE};
use cloudmount_core::{Config, Node, Vfs};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

#[derive(Parser)]
#[command(name = "cloudmount-cli", version, about)]
struct Cli {
    /// Config file (default: %APPDATA%\cloudmount\config.toml).
    #[arg(short, long, global = true)]
    config: Option<PathBuf>,
    /// More logging (-v info, -vv debug).
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    verbose: u8,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Write a sample config file.
    Init,
    /// Sign in to an OAuth provider (Google Drive) by its configured name.
    Auth { provider: String },
    /// Mount the drive (Windows, requires WinFsp). Ctrl+C to unmount.
    Mount {
        /// Override the mount point, e.g. `X:`.
        mount_point: Option<String>,
    },
    /// List a directory of the virtual tree, e.g. `cloudmount-cli ls "\AllDebrid\Magnets"`.
    Ls { path: Option<String> },
    /// Copy a file or folder out of the virtual tree to a local path.
    Cp { src: String, dest: PathBuf },
    /// Write (part of) a file to stdout.
    Cat {
        path: String,
        #[arg(long, default_value_t = 0)]
        offset: u64,
        #[arg(long)]
        length: Option<u64>,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let level = match cli.verbose {
        0 => "warn",
        1 => "info",
        _ => "debug",
    };
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(level)),
        )
        .with_writer(std::io::stderr)
        .init();

    let cfg_path = cli.config.clone().unwrap_or_else(Config::default_path);

    if let Cmd::Init = cli.cmd {
        if cfg_path.exists() {
            bail!("{} already exists", cfg_path.display());
        }
        if let Some(dir) = cfg_path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&cfg_path, SAMPLE_CONFIG)?;
        println!(
            "Wrote {}. Add your API keys, then run `cloudmount-cli mount` (or use the CloudMount tray app).",
            cfg_path.display()
        );
        return Ok(());
    }

    let mut cfg = Config::load(&cfg_path)
        .with_context(|| format!("run `cloudmount-cli init` to create {}", cfg_path.display()))?;

    match cli.cmd {
        Cmd::Init => unreachable!(),
        Cmd::Auth { provider } => auth(&cfg, &provider),
        Cmd::Mount { mount_point } => {
            if let Some(mp) = mount_point {
                cfg.mount_point = mp;
            }
            mount(cfg)
        }
        Cmd::Ls { path } => {
            let vfs = Vfs::from_config(&cfg, None)?;
            ls(&vfs, path.as_deref().unwrap_or("\\"))
        }
        Cmd::Cp { src, dest } => {
            let vfs = Vfs::from_config(&cfg, None)?;
            let started = Instant::now();
            let bytes = cp(&vfs, &src, &dest)?;
            let secs = started.elapsed().as_secs_f64().max(0.001);
            eprintln!(
                "copied {} in {:.1}s ({}/s)",
                human(bytes),
                secs,
                human((bytes as f64 / secs) as u64)
            );
            Ok(())
        }
        Cmd::Cat {
            path,
            offset,
            length,
        } => {
            let vfs = Vfs::from_config(&cfg, None)?;
            let (node, _) = vfs.lookup(&path)?;
            let src = vfs.open(&node)?;
            let end = length
                .map(|l| offset + l)
                .unwrap_or(src.size())
                .min(src.size());
            let mut out = std::io::stdout().lock();
            let mut buf = vec![0u8; 1 << 20];
            let mut pos = offset;
            while pos < end {
                let want = ((end - pos) as usize).min(buf.len());
                let n = src.read_at(pos, &mut buf[..want])?;
                if n == 0 {
                    break;
                }
                out.write_all(&buf[..n])?;
                pos += n as u64;
            }
            Ok(())
        }
    }
}

#[cfg(windows)]
fn mount(cfg: Config) -> Result<()> {
    let mounted = cloudmount_winmount::Mounted::start(&cfg)?;
    println!(
        "Mounted at {}. Press Ctrl+C to unmount.",
        mounted.mount_point
    );
    let (tx, rx) = std::sync::mpsc::channel();
    ctrlc::set_handler(move || {
        let _ = tx.send(());
    })?;
    let _ = rx.recv();
    println!("Unmounting...");
    mounted.stop();
    Ok(())
}

#[cfg(not(windows))]
fn mount(_cfg: Config) -> Result<()> {
    bail!("mounting needs Windows + WinFsp; use `ls` / `cp` / `cat` on this platform")
}

fn auth(cfg: &Config, name: &str) -> Result<()> {
    let p = cfg
        .providers
        .iter()
        .find(|p| p.display_name().eq_ignore_ascii_case(name))
        .with_context(|| format!("no provider named {name:?} in config"))?;
    match p {
        ProviderConfig::Gdrive {
            client_id,
            client_secret,
            ..
        } => {
            let rt =
                cloudmount_core::engine::Engine::new(cloudmount_core::engine::EngineOptions {
                    block_size: 1 << 20,
                    cache_bytes: 1 << 20,
                    readahead: 0,
                    max_connections: 2,
                })?;
            let auth = GoogleAuth::new(
                client_id.clone(),
                client_secret.clone(),
                rt.client.clone(),
                &p.display_name(),
            )?;
            rt.block_on(auth.login(DRIVE_SCOPE))?;
            Ok(())
        }
        _ => bail!(
            "{name} doesn't use interactive sign-in (it uses an API key/token from the config)"
        ),
    }
}

fn ls(vfs: &Arc<Vfs>, path: &str) -> Result<()> {
    let mut kids = vfs.list(path)?;
    kids.sort_by_key(|n| (!n.is_dir(), n.meta().name.to_lowercase()));
    for n in kids {
        let m = n.meta();
        let tag = match &n {
            Node::ArchiveRoot { .. } => "<ARC>",
            _ if m.is_dir => "<DIR>",
            _ => "",
        };
        if m.is_dir {
            println!("{tag:>12}  {}", m.name);
        } else {
            println!("{:>12}  {}", human(m.size), m.name);
        }
    }
    Ok(())
}

fn cp(vfs: &Arc<Vfs>, src: &str, dest: &Path) -> Result<u64> {
    let (node, _) = vfs.lookup(src)?;
    let name = node.meta().name;
    let target = if dest.is_dir() {
        dest.join(&name)
    } else {
        dest.to_path_buf()
    };
    if node.is_dir() {
        std::fs::create_dir_all(&target)?;
        let mut total = 0;
        for child in vfs.list(src)? {
            let child_path = format!(
                "{}\\{}",
                src.trim_end_matches(['\\', '/']),
                child.meta().name
            );
            total += cp(vfs, &child_path, &target)?;
        }
        Ok(total)
    } else {
        let s = vfs.open(&node)?;
        let size = s.size();
        let mut f = std::fs::File::create(&target)?;
        let mut buf = vec![0u8; 1 << 20];
        let mut pos = 0u64;
        while pos < size {
            let n = s.read_at(pos, &mut buf)?;
            if n == 0 {
                break;
            }
            f.write_all(&buf[..n])?;
            pos += n as u64;
            eprint!("\r{}  {} / {}   ", name, human(pos), human(size));
        }
        eprintln!();
        Ok(pos)
    }
}

fn human(n: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}
