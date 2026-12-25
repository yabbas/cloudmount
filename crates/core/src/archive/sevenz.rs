use super::{Entry, Loc, base_name, normalize_path};
use crate::error::{Error, Result};
use crate::source::{ReadSeek, Source};
use crate::spool::SpoolWriter;
use sevenz_rust2::{Archive, BlockDecoder, Password};
use std::sync::Arc;

/// Read the 7z header (located via the start header's offset; usually at
/// the end of the archive) and list members.
pub(super) fn list(src: &Source) -> Result<(Vec<Entry>, Arc<Archive>)> {
    let mut rs = ReadSeek::new(src.clone());
    let archive = Archive::read(&mut rs, &Password::empty())?;
    let mut out = Vec::with_capacity(archive.files.len());
    for (i, f) in archive.files.iter().enumerate() {
        let path = normalize_path(&f.name);
        if path.is_empty() || f.is_anti_item {
            continue;
        }
        let modified = f
            .has_last_modified_date
            .then(|| std::time::SystemTime::from(f.last_modified_date));
        let loc = if f.is_directory {
            Loc::Dir
        } else if !f.has_stream || f.size == 0 {
            // Empty file: zero-length direct range.
            Loc::Direct(vec![])
        } else {
            match archive
                .stream_map
                .file_block_index
                .get(i)
                .copied()
                .flatten()
            {
                Some(block) => Loc::SevenZ { index: i, block },
                None => Loc::Unsupported("7z member has no data block".into()),
            }
        };
        out.push(Entry {
            name: base_name(&path),
            path,
            is_dir: f.is_directory,
            size: if f.is_directory { 0 } else { f.size },
            modified,
            loc,
        });
    }
    Ok((out, Arc::new(archive)))
}

/// Decode just the block holding member `index`. For non-solid archives
/// that is exactly this member's data; for solid archives the decoder must
/// run through earlier members of the same block (a 7z format limitation).
pub(super) fn extract(
    src: Source,
    archive: Arc<Archive>,
    block: usize,
    index: usize,
    w: &mut SpoolWriter,
) -> Result<()> {
    let mut rs = ReadSeek::new(src);
    let password = Password::empty();
    let target: *const _ = &archive.files[index];
    let (target_name, target_size) = (archive.files[index].name.clone(), archive.files[index].size);
    let mut found = false;
    let decoder = BlockDecoder::new(1, block, &archive, &password, &mut rs);
    let mut io_err: Option<std::io::Error> = None;
    decoder.for_each_entries(
        &mut |entry: &sevenz_rust2::ArchiveEntry, reader: &mut dyn std::io::Read| {
            if std::ptr::eq(entry, target)
                || (entry.name == target_name && entry.size == target_size)
            {
                found = true;
                if let Err(e) = std::io::copy(reader, w) {
                    io_err = Some(e);
                }
                return Ok(false); // stop
            }
            Ok(true)
        },
    )?;
    if let Some(e) = io_err {
        return Err(e.into());
    }
    if !found {
        return Err(Error::archive("7z member not found in its block"));
    }
    Ok(())
}
