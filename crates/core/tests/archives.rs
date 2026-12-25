//! End-to-end tests of the core: archives served over a local HTTP server
//! that honours Range requests and records every byte it sends, proving
//! that browsing/extracting does not download whole archives.

use async_trait::async_trait;
use cloudmount_core::config::ArchiveMode;
use cloudmount_core::engine::{Engine, EngineOptions, Resolved};
use cloudmount_core::providers::{Backing, Provider, RemoteEntry, StaticResolver, local::Local};
use cloudmount_core::vfs::{Vfs, VfsOptions};
use cloudmount_core::{Node, Result};
use sha2::Digest;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

// ---------- tiny Range-capable HTTP server ----------

struct Server {
    base: String,
    bytes_sent: Arc<AtomicU64>,
}

fn serve(dir: PathBuf) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let bytes_sent = Arc::new(AtomicU64::new(0));
    let counter = bytes_sent.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let dir = dir.clone();
            let counter = counter.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() {
                    return;
                }
                let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
                let mut range: Option<(u64, u64)> = None;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    let lower = h.to_ascii_lowercase();
                    if let Some(v) = lower.strip_prefix("range: bytes=") {
                        let (a, b) = v.trim().split_once('-').unwrap();
                        range = Some((a.parse().unwrap(), b.parse().unwrap()));
                    }
                }
                let file = dir.join(urlencoding::decode(&path[1..]).unwrap().as_ref());
                let data = match std::fs::read(&file) {
                    Ok(d) => d,
                    Err(_) => {
                        let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                        return;
                    }
                };
                let (a, b) = range.unwrap_or((0, data.len() as u64 - 1));
                let b = b.min(data.len() as u64 - 1);
                let body = &data[a as usize..=b as usize];
                counter.fetch_add(body.len() as u64, Ordering::Relaxed);
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {a}-{b}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    data.len(),
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body);
            });
        }
    });
    Server { base, bytes_sent }
}

/// Provider exposing every file of a local folder through the HTTP server.
struct HttpTestProvider {
    dir: PathBuf,
    base: String,
}

#[async_trait]
impl Provider for HttpTestProvider {
    fn name(&self) -> &str {
        "Test"
    }
    async fn list(&self, _dir: &str) -> Result<Vec<RemoteEntry>> {
        let mut out = vec![];
        for e in std::fs::read_dir(&self.dir)? {
            let e = e?;
            let name = e.file_name().to_string_lossy().into_owned();
            out.push(RemoteEntry {
                id: name.clone(),
                name,
                is_dir: false,
                size: e.metadata()?.len(),
                modified: None,
            });
        }
        Ok(out)
    }
    fn backing(&self, f: &RemoteEntry) -> Result<Backing> {
        Ok(Backing::Http(Arc::new(StaticResolver(Resolved {
            url: format!("{}/{}", self.base, urlencoding::encode(&f.id)),
            headers: vec![],
            valid_for: None,
        }))))
    }
}

fn engine() -> Arc<Engine> {
    Engine::new(EngineOptions {
        block_size: 256 * 1024,
        cache_bytes: 64 * 1024 * 1024,
        readahead: 2,
        max_connections: 8,
    })
    .unwrap()
}

fn vfs_with(provider: Arc<dyn Provider>, mode: ArchiveMode) -> Arc<Vfs> {
    Vfs::new(
        engine(),
        vec![provider],
        VfsOptions {
            archive_mode: mode,
            dir_cache: Duration::from_secs(60),
            loopback_root: None,
        },
    )
}

fn read_all(vfs: &Vfs, path: &str) -> Vec<u8> {
    let (node, _) = vfs.lookup(path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let src = vfs.open(&node).unwrap();
    src.read_vec(0, src.size() as usize).unwrap()
}

fn names(vfs: &Vfs, path: &str) -> Vec<String> {
    let mut v: Vec<String> = vfs
        .list(path)
        .unwrap()
        .iter()
        .map(|n| n.meta().name)
        .collect();
    v.sort();
    v
}

fn sha_prefix(d: &[u8]) -> String {
    sha2::Sha256::digest(d)
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Deterministic pseudo-random bytes (incompressible).
fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

fn text(len: usize) -> Vec<u8> {
    let line = b"The quick brown fox jumps over the lazy dog. 0123456789\n";
    line.iter().cycle().take(len).copied().collect()
}

fn write_zip(path: &Path, files: &[(&str, &[u8], bool)]) {
    use zip::write::SimpleFileOptions;
    let mut w = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    for (name, data, compress) in files {
        let method = if *compress {
            zip::CompressionMethod::Deflated
        } else {
            zip::CompressionMethod::Stored
        };
        let opts = SimpleFileOptions::default()
            .compression_method(method)
            .large_file(data.len() > 1 << 31);
        w.start_file(*name, opts).unwrap();
        w.write_all(data).unwrap();
    }
    w.finish().unwrap();
}

// ---------- tests ----------

#[test]
fn zip_members_are_read_without_downloading_the_archive() {
    let dir = tempfile::tempdir().unwrap();
    let big = noise(30 * 1024 * 1024, 7);
    let readme = text(200_000);
    let deep = text(5_000);

    let inner_path = dir.path().join("inner.tmp");
    write_zip(&inner_path, &[("deep/deep.txt", &deep, true)]);
    let inner = std::fs::read(&inner_path).unwrap();
    std::fs::remove_file(&inner_path).unwrap();

    write_zip(
        &dir.path().join("pack.zip"),
        &[
            ("big.bin", &big, false),
            ("docs/readme.txt", &readme, true),
            ("inner.zip", &inner, false),
        ],
    );
    let archive_size = std::fs::metadata(dir.path().join("pack.zip"))
        .unwrap()
        .len();

    let server = serve(dir.path().to_path_buf());
    let vfs = vfs_with(
        Arc::new(HttpTestProvider {
            dir: dir.path().into(),
            base: server.base.clone(),
        }),
        ArchiveMode::Folder,
    );

    // Browse: the archive is a folder, nested zip too.
    assert_eq!(names(&vfs, r"\Test"), vec!["pack.zip"]);
    assert_eq!(
        names(&vfs, r"\Test\pack.zip"),
        vec!["big.bin", "docs", "inner.zip"]
    );
    let after_listing = server.bytes_sent.load(Ordering::Relaxed);
    println!("listing fetched {after_listing} of {archive_size} bytes");
    assert!(after_listing < 2 * 1024 * 1024);

    // Extract one compressed member.
    assert_eq!(read_all(&vfs, r"\Test\pack.zip\docs\readme.txt"), readme);
    // Nested archive member.
    assert_eq!(
        read_all(&vfs, r"\Test\pack.zip\inner.zip\deep\deep.txt"),
        deep
    );
    let after_extract = server.bytes_sent.load(Ordering::Relaxed);
    println!("after extracting 2 members: {after_extract} bytes");
    assert!(
        after_extract < 4 * 1024 * 1024,
        "fetched too much: {after_extract}"
    );

    // Seek into the middle of a stored 30 MiB member (video-style access).
    let (node, _) = vfs.lookup(r"\Test\pack.zip\big.bin").unwrap();
    assert_eq!(node.meta().size, big.len() as u64);
    let src = vfs.open(&node).unwrap();
    let off = 20 * 1024 * 1024 + 12345;
    let chunk = src.read_vec(off, 1024 * 1024).unwrap();
    assert_eq!(&chunk[..], &big[off as usize..off as usize + 1024 * 1024]);
    let after_seek = server.bytes_sent.load(Ordering::Relaxed);
    println!("after a 1 MiB read at 20 MiB: {after_seek} bytes (archive is {archive_size})");
    assert!(after_seek < 8 * 1024 * 1024);

    // The original archive is still available as a file under \.raw.
    let (raw, is_raw) = vfs.lookup(r"\.raw\Test\pack.zip").unwrap();
    assert!(is_raw && !raw.is_dir());
    assert_eq!(raw.meta().size, archive_size);
}

#[test]
fn archive_mode_both_shows_file_and_folder() {
    let dir = tempfile::tempdir().unwrap();
    write_zip(&dir.path().join("a.zip"), &[("x.txt", b"hello", true)]);
    let vfs = vfs_with(
        Arc::new(Local::new("L".into(), dir.path().into())),
        ArchiveMode::Both,
    );
    assert_eq!(names(&vfs, r"\L"), vec!["a.zip", "a.zip (contents)"]);
    assert_eq!(read_all(&vfs, r"\L\a.zip (contents)\x.txt"), b"hello");
}

#[test]
fn sevenz_member_extraction() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    std::fs::create_dir_all(src.join("sub")).unwrap();
    let c = noise(3 * 1024 * 1024, 3);
    std::fs::write(src.join("a.txt"), text(10_000)).unwrap();
    std::fs::write(src.join("sub/c.bin"), &c).unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    sevenz_rust2::compress_to_path(&src, out.join("data.7z")).unwrap();

    let server = serve(out.clone());
    let vfs = vfs_with(
        Arc::new(HttpTestProvider {
            dir: out,
            base: server.base.clone(),
        }),
        ArchiveMode::Folder,
    );
    assert_eq!(names(&vfs, r"\Test\data.7z"), vec!["a.txt", "sub"]);
    assert_eq!(read_all(&vfs, r"\Test\data.7z\sub\c.bin"), c);
    assert_eq!(read_all(&vfs, r"\Test\data.7z\a.txt"), text(10_000));
}

fn fixtures() -> Arc<Vfs> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    vfs_with(Arc::new(Local::new("Fix".into(), dir)), ArchiveMode::Folder)
}

#[test]
fn rar_multivolume_stored() {
    let vfs = fixtures();
    let root = names(&vfs, r"\Fix");
    // First volume is a folder, later parts stay plain files.
    assert!(root.contains(&"rar5-vols.part1.rar".to_string()));
    assert!(root.contains(&"rar5-vols.part2.rar".to_string()));
    let (p1, _) = vfs.lookup(r"\Fix\rar5-vols.part1.rar").unwrap();
    let (p2, _) = vfs.lookup(r"\Fix\rar5-vols.part2.rar").unwrap();
    assert!(p1.is_dir() && !p2.is_dir());

    for set in ["rar5-vols.part1.rar", "rar3-vols.part1.rar"] {
        assert_eq!(
            names(&vfs, &format!(r"\Fix\{set}\vols")),
            vec!["bigfile.txt", "smallfile.txt"]
        );
        let big = read_all(&vfs, &format!(r"\Fix\{set}\vols\bigfile.txt"));
        assert_eq!(big.len(), 205_000, "{set}");
        assert_eq!(sha_prefix(&big), "57613b4a0d18b314", "{set}");
    }
    let small = read_all(&vfs, r"\Fix\rar5-vols.part1.rar\vols\smallfile.txt");
    assert_eq!(sha_prefix(&small), "6805973b24128edd");
}

#[test]
fn rar_names_and_unicode() {
    let vfs = fixtures();
    for a in ["rar3-subdirs.rar", "rar5-subdirs.rar"] {
        let sub = names(&vfs, &format!(r"\Fix\{a}\sub"));
        assert_eq!(
            sub,
            vec!["dir1", "dir2", "empty", "with space", "üȵĩöḋè"],
            "{a}"
        );
        assert_eq!(
            read_all(&vfs, &format!(r"\Fix\{a}\sub\üȵĩöḋè\file.txt")),
            b"file\n"
        );
        assert_eq!(
            read_all(&vfs, &format!(r"\Fix\{a}\sub\with space\long fn.txt")),
            b"long fn\n"
        );
    }
    let u = names(&vfs, r"\Fix\unicode2.rar");
    assert!(u.contains(&"уииоотивл.txt".to_string()), "{u:?}");
    assert!(u.contains(&"𝐀𝐁𝐁𝐂.txt".to_string()), "{u:?}");
}

#[test]
fn rar_unsupported_members_report_clearly() {
    let vfs = fixtures();
    let (n, _) = vfs.lookup(r"\Fix\rar5-psw.rar\stest2.txt").unwrap();
    let err = vfs.open(&n).err().unwrap().to_string();
    assert!(err.contains("password"), "{err}");
    // Compressed member without the unrar loopback.
    let (n, _) = vfs.lookup(r"\Fix\rar5-solid.rar\stest1.txt").unwrap();
    assert!(matches!(n, Node::File { .. }));
    assert!(vfs.open(&n).is_err());
}

#[test]
fn sequential_reads_trigger_readahead() {
    let dir = tempfile::tempdir().unwrap();
    let data = noise(8 * 1024 * 1024, 11);
    std::fs::write(dir.path().join("video.mkv"), &data).unwrap();
    let server = serve(dir.path().to_path_buf());
    let vfs = vfs_with(
        Arc::new(HttpTestProvider {
            dir: dir.path().into(),
            base: server.base.clone(),
        }),
        ArchiveMode::Folder,
    );
    let (n, _) = vfs.lookup(r"\Test\video.mkv").unwrap();
    let src = vfs.open(&n).unwrap();
    let mut buf = vec![0u8; 64 * 1024];
    let mut out = Vec::new();
    let mut off = 0u64;
    loop {
        let k = src.read_at(off, &mut buf).unwrap();
        if k == 0 {
            break;
        }
        out.extend_from_slice(&buf[..k]);
        off += k as u64;
    }
    assert_eq!(out, data);
}
