//! Native RAR4 / RAR5 header parser.
//!
//! We parse block headers ourselves (instead of using unrar) because unrar
//! can only open local paths, and because we want the exact byte offsets of
//! each member's packed data. That makes *stored* members (`rar -m0`, the
//! norm for video releases) directly range-readable and seekable, across all
//! volumes of a multi-volume set, without decompression.
//!
//! Compressed members are listed normally and extracted with unrar (feature
//! `unrar`), which reads the archive back through the mounted drive.

use super::{Entry, Loc, base_name, normalize_path};
use crate::error::{Error, Result};
use crate::source::Source;
use crate::util::{from_dos, from_unix};
use std::time::SystemTime;

const SIG5: [u8; 8] = [0x52, 0x61, 0x72, 0x21, 0x1A, 0x07, 0x01, 0x00];
const SIG4: [u8; 7] = [0x52, 0x61, 0x72, 0x21, 0x1A, 0x07, 0x00];

/// `name.part07.rar` → 7.
pub fn part_number(lower: &str) -> Option<u32> {
    let stem = lower.strip_suffix(".rar")?;
    let idx = stem.rfind(".part")?;
    let digits = &stem[idx + 5..];
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Given the first volume's name and the names in the same directory,
/// return the ordered volume names (first volume included).
pub fn volume_set(first: &str, siblings: &[String]) -> Vec<String> {
    let lower = first.to_ascii_lowercase();
    if let Some(n) = part_number(&lower) {
        let stem = &lower[..lower.len() - 4];
        let base = &stem[..stem.rfind(".part").unwrap()];
        let mut parts: Vec<(u32, String)> = siblings
            .iter()
            .filter_map(|s| {
                let l = s.to_ascii_lowercase();
                let pn = part_number(&l)?;
                let st = &l[..l.len() - 4];
                (st[..st.rfind(".part")?] == *base && pn >= n).then(|| (pn, s.clone()))
            })
            .collect();
        parts.sort();
        parts.dedup_by_key(|p| p.0);
        // Stop at the first gap.
        let mut out = Vec::new();
        for (i, (pn, name)) in parts.into_iter().enumerate() {
            if pn != n + i as u32 {
                break;
            }
            out.push(name);
        }
        if out.is_empty() {
            out.push(first.to_string());
        }
        return out;
    }
    // Old naming: x.rar, x.r00, x.r01, ...
    let base = &lower[..lower.len().saturating_sub(4)];
    let mut olds: Vec<(u32, String)> = siblings
        .iter()
        .filter_map(|s| {
            let l = s.to_ascii_lowercase();
            let (b, ext) = l.rsplit_once('.')?;
            if b != base || ext.len() != 3 || !ext.starts_with('r') {
                return None;
            }
            ext[1..].parse::<u32>().ok().map(|n| (n, s.clone()))
        })
        .collect();
    olds.sort();
    let mut out = vec![first.to_string()];
    for (i, (n, name)) in olds.into_iter().enumerate() {
        if n != i as u32 {
            break;
        }
        out.push(name);
    }
    out
}

#[derive(Debug)]
struct VolFile {
    name: String,
    is_dir: bool,
    unp_size: u64,
    mtime: Option<SystemTime>,
    data_off: u64,
    data_len: u64,
    split_before: bool,
    split_after: bool,
    stored: bool,
    encrypted: bool,
}

pub(super) fn list(volumes: &[Source]) -> Result<Vec<Entry>> {
    // Volumes are independent: parse their headers in parallel.
    let parsed: Vec<Result<Vec<VolFile>>> = std::thread::scope(|s| {
        let handles: Vec<_> = volumes
            .iter()
            .map(|v| s.spawn(move || parse_volume(v)))
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err(Error::archive("parser panicked")))
            })
            .collect()
    });

    struct Acc {
        entry: Entry,
        segments: Vec<(usize, u64, u64)>,
        stored: bool,
        encrypted: bool,
        open: bool, // expects continuation in next volume
        raw_name: String,
    }
    let mut accs: Vec<Acc> = Vec::new();
    for (v, res) in parsed.into_iter().enumerate() {
        let files = match res {
            Ok(f) => f,
            Err(e) if v == 0 => return Err(e),
            Err(e) => {
                tracing::warn!("RAR volume {} unreadable: {e}", v + 1);
                break;
            }
        };
        for f in files {
            if f.split_before {
                if let Some(a) = accs
                    .iter_mut()
                    .rev()
                    .find(|a| a.open && a.raw_name == f.name)
                {
                    a.segments.push((v, f.data_off, f.data_len));
                    a.open = f.split_after;
                    continue;
                }
                // Continuation of something that started before this set.
                continue;
            }
            let path = normalize_path(&f.name);
            if path.is_empty() {
                continue;
            }
            accs.push(Acc {
                entry: Entry {
                    name: base_name(&path),
                    path,
                    is_dir: f.is_dir,
                    size: if f.is_dir { 0 } else { f.unp_size },
                    modified: f.mtime,
                    loc: Loc::Dir,
                },
                segments: vec![(v, f.data_off, f.data_len)],
                stored: f.stored,
                encrypted: f.encrypted,
                open: f.split_after,
                raw_name: f.name,
            });
        }
    }

    Ok(accs
        .into_iter()
        .map(|a| {
            let mut e = a.entry;
            e.loc = if e.is_dir {
                Loc::Dir
            } else if a.encrypted {
                Loc::Unsupported("password-protected RAR member".into())
            } else if a.open {
                Loc::Unsupported("next RAR volume is missing".into())
            } else if a.stored {
                let total: u64 = a.segments.iter().map(|s| s.2).sum();
                if total != e.size {
                    Loc::Unsupported(format!("stored size mismatch ({total} vs {})", e.size))
                } else {
                    Loc::Direct(a.segments)
                }
            } else {
                Loc::RarCompressed {
                    name_in_archive: a.raw_name.clone(),
                }
            };
            e
        })
        .collect())
}

fn parse_volume(src: &Source) -> Result<Vec<VolFile>> {
    let sig = src.read_vec(0, 8)?;
    if sig.len() >= 8 && sig[..8] == SIG5 {
        parse_rar5(src)
    } else if sig.len() >= 7 && sig[..7] == SIG4 {
        parse_rar4(src)
    } else {
        Err(Error::archive(
            "not a RAR archive (SFX archives are not supported)",
        ))
    }
}

struct Cur<'a> {
    b: &'a [u8],
    p: usize,
}

impl<'a> Cur<'a> {
    fn vint(&mut self) -> Result<u64> {
        let (v, n) = vint(&self.b[self.p.min(self.b.len())..])?;
        self.p += n;
        Ok(v)
    }
    fn u32(&mut self) -> Result<u32> {
        let s = self.bytes(4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }
    fn bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.p.checked_add(n).filter(|e| *e <= self.b.len());
        let end = end.ok_or_else(|| Error::archive("truncated RAR header"))?;
        let s = &self.b[self.p..end];
        self.p = end;
        Ok(s)
    }
}

fn vint(b: &[u8]) -> Result<(u64, usize)> {
    let mut v = 0u64;
    for (i, byte) in b.iter().take(10).enumerate() {
        v |= ((byte & 0x7f) as u64) << (7 * i);
        if byte & 0x80 == 0 {
            return Ok((v, i + 1));
        }
    }
    Err(Error::archive("bad RAR vint"))
}

fn parse_rar5(src: &Source) -> Result<Vec<VolFile>> {
    let size = src.size();
    let mut pos = 8u64;
    let mut out = Vec::new();
    while pos + 7 <= size {
        let head = src.read_vec(pos, 7)?;
        let (hsize, n) = vint(&head[4..])?;
        if hsize == 0 || hsize > 2 * 1024 * 1024 {
            return Err(Error::archive("bad RAR5 header size"));
        }
        let body = src.read_vec(pos + 4 + n as u64, hsize as usize)?;
        if body.len() as u64 != hsize {
            break; // truncated volume
        }
        let mut c = Cur { b: &body, p: 0 };
        let htype = c.vint()?;
        let hflags = c.vint()?;
        let extra_size = if hflags & 0x1 != 0 { c.vint()? } else { 0 };
        let data_size = if hflags & 0x2 != 0 { c.vint()? } else { 0 };
        let data_off = pos + 4 + n as u64 + hsize;

        match htype {
            2 => {
                let fflags = c.vint()?;
                let unp_size = c.vint()?;
                let _attr = c.vint()?;
                let mtime = if fflags & 0x2 != 0 {
                    from_unix(c.u32()? as i64)
                } else {
                    None
                };
                if fflags & 0x4 != 0 {
                    c.u32()?; // data CRC32
                }
                let comp = c.vint()?;
                let _host = c.vint()?;
                let nlen = c.vint()? as usize;
                let name = String::from_utf8_lossy(c.bytes(nlen)?).into_owned();

                // Extra area: look for a file-encryption record (type 1).
                let mut encrypted = false;
                let ex_start = (hsize - extra_size) as usize;
                if extra_size > 0 && ex_start <= body.len() {
                    let mut e = Cur {
                        b: &body[ex_start..],
                        p: 0,
                    };
                    while e.p < e.b.len() {
                        let Ok(rsize) = e.vint() else { break };
                        let rstart = e.p;
                        let Ok(rtype) = e.vint() else { break };
                        if rtype == 1 {
                            encrypted = true;
                        }
                        e.p = rstart + rsize as usize;
                    }
                }

                out.push(VolFile {
                    name,
                    is_dir: fflags & 0x1 != 0,
                    unp_size,
                    mtime,
                    data_off,
                    data_len: data_size,
                    split_before: hflags & 0x8 != 0,
                    split_after: hflags & 0x10 != 0,
                    stored: (comp >> 7) & 0x7 == 0,
                    encrypted,
                });
            }
            4 => {
                return Err(Error::Unsupported(
                    "RAR archive with encrypted file names (password required)".into(),
                ));
            }
            5 => break, // end of archive
            _ => {}     // main (1), service (3: comments, quick-open, ...)
        }
        pos = data_off + data_size;
    }
    Ok(out)
}

fn parse_rar4(src: &Source) -> Result<Vec<VolFile>> {
    let size = src.size();
    let mut pos = 0u64;
    let mut out = Vec::new();
    while pos + 7 <= size {
        let h = src.read_vec(pos, 7)?;
        if h.len() < 7 {
            break;
        }
        let htype = h[2];
        let flags = u16::from_le_bytes([h[3], h[4]]);
        let hsize = u16::from_le_bytes([h[5], h[6]]) as u64;
        if hsize < 7 {
            return Err(Error::archive("bad RAR4 header"));
        }
        let mut add_size = 0u64;
        if flags & 0x8000 != 0 {
            let a = src.read_vec(pos + 7, 4)?;
            if a.len() == 4 {
                add_size = u32::from_le_bytes([a[0], a[1], a[2], a[3]]) as u64;
            }
        }
        match htype {
            0x73 if flags & 0x0080 != 0 => {
                return Err(Error::Unsupported(
                    "RAR archive with encrypted file names (password required)".into(),
                ));
            }
            0x74 => {
                let b = src.read_vec(pos, hsize as usize)?;
                if (b.len() as u64) < hsize || b.len() < 32 {
                    break;
                }
                let u32at = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
                let mut pack = u32at(7) as u64;
                let mut unp = u32at(11) as u64;
                let ftime = u32at(20);
                let method = b[25];
                let name_size = u16::from_le_bytes([b[26], b[27]]) as usize;
                let mut name_at = 32;
                if flags & 0x100 != 0 && b.len() >= 40 {
                    pack |= (u32at(32) as u64) << 32;
                    unp |= (u32at(36) as u64) << 32;
                    name_at = 40;
                }
                let raw = b
                    .get(name_at..name_at + name_size)
                    .ok_or_else(|| Error::archive("truncated RAR4 file name"))?;
                let name = if flags & 0x200 != 0 {
                    decode_rar4_unicode(raw)
                } else {
                    String::from_utf8(raw.to_vec())
                        .unwrap_or_else(|_| raw.iter().map(|&c| c as char).collect())
                };
                let data_off = pos + hsize;
                out.push(VolFile {
                    name: name.replace('\\', "/"),
                    is_dir: flags & 0xE0 == 0xE0,
                    unp_size: unp,
                    mtime: from_dos(ftime),
                    data_off,
                    data_len: pack,
                    split_before: flags & 0x01 != 0,
                    split_after: flags & 0x02 != 0,
                    stored: method == 0x30,
                    encrypted: flags & 0x04 != 0,
                });
                pos = data_off + pack;
                continue;
            }
            0x7b => break,
            _ => {}
        }
        pos += hsize + add_size;
    }
    Ok(out)
}

/// RAR 3.x Unicode file name encoding: `ascii\0compressed-utf16`.
fn decode_rar4_unicode(raw: &[u8]) -> String {
    let Some(zero) = raw.iter().position(|&b| b == 0) else {
        return String::from_utf8_lossy(raw).into_owned();
    };
    let std_name = &raw[..zero];
    let enc = &raw[zero + 1..];
    if enc.is_empty() {
        return String::from_utf8_lossy(std_name).into_owned();
    }
    let mut out: Vec<u16> = Vec::new();
    let high = enc[0] as u16;
    let mut p = 1usize;
    let (mut flags, mut flag_bits) = (0u8, 0u32);
    let get = |i: usize| enc.get(i).copied();
    while p < enc.len() {
        if flag_bits == 0 {
            flags = enc[p];
            p += 1;
            flag_bits = 8;
        }
        match flags >> 6 {
            0 => {
                let Some(c) = get(p) else { break };
                out.push(c as u16);
                p += 1;
            }
            1 => {
                let Some(c) = get(p) else { break };
                out.push(c as u16 | (high << 8));
                p += 1;
            }
            2 => {
                let (Some(lo), Some(hi)) = (get(p), get(p + 1)) else {
                    break;
                };
                out.push(lo as u16 | ((hi as u16) << 8));
                p += 2;
            }
            _ => {
                let Some(len) = get(p) else { break };
                p += 1;
                if len & 0x80 != 0 {
                    let Some(corr) = get(p) else { break };
                    p += 1;
                    for _ in 0..(len & 0x7f) as usize + 2 {
                        let Some(&s) = std_name.get(out.len()) else {
                            break;
                        };
                        out.push((s.wrapping_add(corr) as u16) | (high << 8));
                    }
                } else {
                    for _ in 0..len as usize + 2 {
                        let Some(&s) = std_name.get(out.len()) else {
                            break;
                        };
                        out.push(s as u16);
                    }
                }
            }
        }
        flags <<= 2;
        flag_bits -= 2;
    }
    String::from_utf16_lossy(&out)
}

/// Extract a compressed member with unrar, reading the archive through
/// `archive_path` (on Windows: the raw archive on the mounted drive, so only
/// the needed byte ranges are fetched).
#[cfg(feature = "unrar")]
pub(super) fn extract_unrar(
    archive_path: &std::path::Path,
    name_in_archive: &str,
    w: &mut crate::spool::SpoolWriter,
) -> Result<()> {
    let tmp = tempfile::NamedTempFile::new()?;
    let target = name_in_archive.replace('\\', "/");
    let mut archive = unrar::Archive::new(archive_path)
        .open_for_processing()
        .map_err(|e| Error::archive(format!("unrar: {e}")))?;
    loop {
        let Some(header) = archive
            .read_header()
            .map_err(|e| Error::archive(format!("unrar: {e}")))?
        else {
            return Err(Error::NotFound(name_in_archive.into()));
        };
        let fname = header.entry().filename.to_string_lossy().replace('\\', "/");
        if fname == target {
            header
                .extract_to(tmp.path())
                .map_err(|e| Error::archive(format!("unrar: {e}")))?;
            let mut f = std::fs::File::open(tmp.path())?;
            std::io::copy(&mut f, w)?;
            return Ok(());
        }
        archive = header
            .skip()
            .map_err(|e| Error::archive(format!("unrar: {e}")))?;
    }
}

#[cfg(not(feature = "unrar"))]
pub(super) fn extract_unrar(
    _archive_path: &std::path::Path,
    _name_in_archive: &str,
    _w: &mut crate::spool::SpoolWriter,
) -> Result<()> {
    Err(Error::Unsupported(
        "compressed RAR members need a build with the `unrar` feature".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volumes() {
        let sib: Vec<String> = [
            "a.part1.rar",
            "a.part2.rar",
            "a.part3.rar",
            "b.part1.rar",
            "a.part5.rar",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(
            volume_set("a.part1.rar", &sib),
            vec!["a.part1.rar", "a.part2.rar", "a.part3.rar"]
        );
        let old: Vec<String> = ["x.rar", "x.r00", "x.r01", "x.r03"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(volume_set("x.rar", &old), vec!["x.rar", "x.r00", "x.r01"]);
        assert_eq!(part_number("movie.part02.rar"), Some(2));
    }
}
