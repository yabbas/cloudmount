use super::{Entry, Loc, base_name, normalize_path};
use crate::error::{Error, Result};
use crate::source::{ReadSeek, Source};
use crate::spool::SpoolWriter;
use std::time::{Duration, UNIX_EPOCH};
use zip::CompressionMethod;

/// List members using only the central directory (EOCD + CD reads).
pub(super) fn list(src: &Source) -> Result<Vec<Entry>> {
    let archive = zip::ZipArchive::new(ReadSeek::new(src.clone()))?;
    let mut out = Vec::with_capacity(archive.len());
    for i in 0..archive.len() {
        let f = archive.by_index_data(i)?;
        let raw_name = f.name()?.to_string();
        let path = normalize_path(&raw_name);
        if path.is_empty() {
            continue;
        }
        let modified = f.last_modified().and_then(|dt| {
            let secs = days(dt.year() as i64, dt.month() as u32, dt.day() as u32) * 86400
                + dt.hour() as i64 * 3600
                + dt.minute() as i64 * 60
                + dt.second() as i64;
            (secs > 0).then(|| UNIX_EPOCH + Duration::from_secs(secs as u64))
        });
        let is_dir = f.is_dir();
        let loc = if is_dir {
            Loc::Dir
        } else if f.encrypted() {
            Loc::Unsupported("encrypted zip member".into())
        } else if f.compression() == CompressionMethod::Stored {
            Loc::ZipStored {
                header_start: f.header_start(),
                len: f.size(),
            }
        } else {
            Loc::ZipCompressed { index: i }
        };
        out.push(Entry {
            name: base_name(&path),
            path,
            is_dir,
            size: if is_dir { 0 } else { f.size() },
            modified,
            loc,
        });
    }
    Ok(out)
}

fn days(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719468
}

/// Offset of a member's data: local header (30 bytes) + name + extra field.
pub(super) fn data_start(src: &Source, header_start: u64) -> Result<u64> {
    let h = src.read_vec(header_start, 30)?;
    if h.len() < 30 || h[0..4] != [0x50, 0x4b, 0x03, 0x04] {
        return Err(Error::archive("bad zip local header"));
    }
    let name_len = u16::from_le_bytes([h[26], h[27]]) as u64;
    let extra_len = u16::from_le_bytes([h[28], h[29]]) as u64;
    Ok(header_start + 30 + name_len + extra_len)
}

/// Decompress one member (any method the zip crate supports) into a spool.
pub(super) fn extract(src: Source, index: usize, w: &mut SpoolWriter) -> Result<()> {
    let mut archive = zip::ZipArchive::new(ReadSeek::new(src))?;
    let mut f = archive.by_index(index)?;
    std::io::copy(&mut f, w)?;
    Ok(())
}
