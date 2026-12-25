//! Random-access byte sources. Everything readable in the VFS — a remote
//! file, a slice of an archive, a decompressed spool — is a `RandomRead`,
//! which is what lets archives nest (a zip inside a rar inside Drive).

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::Arc;

pub trait RandomRead: Send + Sync {
    fn size(&self) -> u64;

    /// Read up to `buf.len()` bytes at `offset`. Returns 0 only at EOF.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize>;

    /// Fill as much of `buf` as the source allows (short only at EOF).
    fn read_full_at(&self, mut offset: u64, mut buf: &mut [u8]) -> io::Result<usize> {
        let mut total = 0;
        while !buf.is_empty() {
            let n = self.read_at(offset, buf)?;
            if n == 0 {
                break;
            }
            total += n;
            offset += n as u64;
            buf = &mut buf[n..];
        }
        Ok(total)
    }

    fn read_vec(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        let len = len.min(self.size().saturating_sub(offset) as usize);
        let mut v = vec![0u8; len];
        let n = self.read_full_at(offset, &mut v)?;
        v.truncate(n);
        Ok(v)
    }
}

pub type Source = Arc<dyn RandomRead>;

/// Adapts a `RandomRead` to `Read + Seek` for archive crates.
pub struct ReadSeek {
    src: Source,
    pos: u64,
}

impl ReadSeek {
    pub fn new(src: Source) -> Self {
        Self { src, pos: 0 }
    }
}

impl Read for ReadSeek {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.src.read_at(self.pos, buf)?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for ReadSeek {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let size = self.src.size() as i128;
        let new = match pos {
            SeekFrom::Start(p) => p as i128,
            SeekFrom::End(d) => size + d as i128,
            SeekFrom::Current(d) => self.pos as i128 + d as i128,
        };
        if new < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek before start",
            ));
        }
        self.pos = new as u64;
        Ok(self.pos)
    }
}

/// A byte range of one or more underlying sources, concatenated. Used for
/// uncompressed ("stored") archive members — including ones split across
/// multi-volume RAR parts — so they stay fully seekable for video streaming.
pub struct Segmented {
    parts: Vec<(Source, u64, u64)>, // (source, offset, len)
    size: u64,
}

impl Segmented {
    pub fn new(parts: Vec<(Source, u64, u64)>) -> Self {
        let size = parts.iter().map(|p| p.2).sum();
        Self { parts, size }
    }
    pub fn single(src: Source, offset: u64, len: u64) -> Self {
        Self::new(vec![(src, offset, len)])
    }
}

impl RandomRead for Segmented {
    fn size(&self) -> u64 {
        self.size
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let mut base = 0u64;
        for (src, off, len) in &self.parts {
            if offset < base + len {
                let within = offset - base;
                let want = buf.len().min((len - within) as usize);
                return src.read_at(off + within, &mut buf[..want]);
            }
            base += len;
        }
        Ok(0)
    }
}

/// A file on local disk.
pub struct LocalFile {
    file: File,
    size: u64,
}

impl LocalFile {
    pub fn open(path: &std::path::Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let size = file.metadata()?.len();
        Ok(Self { file, size })
    }
}

impl RandomRead for LocalFile {
    fn size(&self) -> u64 {
        self.size
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if offset >= self.size {
            return Ok(0);
        }
        pread(&self.file, offset, buf)
    }
}

/// In-memory bytes (tests, small decoded members).
pub struct MemSource(pub Vec<u8>);

impl RandomRead for MemSource {
    fn size(&self) -> u64 {
        self.0.len() as u64
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if offset >= self.0.len() as u64 {
            return Ok(0);
        }
        let s = &self.0[offset as usize..];
        let n = s.len().min(buf.len());
        buf[..n].copy_from_slice(&s[..n]);
        Ok(n)
    }
}

#[cfg(unix)]
pub fn pread(f: &File, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(f, buf, offset)
}
#[cfg(windows)]
pub fn pread(f: &File, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(f, buf, offset)
}
#[cfg(unix)]
pub fn pwrite_all(f: &File, mut offset: u64, mut buf: &[u8]) -> io::Result<()> {
    while !buf.is_empty() {
        let n = std::os::unix::fs::FileExt::write_at(f, buf, offset)?;
        offset += n as u64;
        buf = &buf[n..];
    }
    Ok(())
}
#[cfg(windows)]
pub fn pwrite_all(f: &File, mut offset: u64, mut buf: &[u8]) -> io::Result<()> {
    while !buf.is_empty() {
        let n = std::os::windows::fs::FileExt::seek_write(f, buf, offset)?;
        offset += n as u64;
        buf = &buf[n..];
    }
    Ok(())
}
