//! Spools: decompress a compressed archive member to a temp file in the
//! background while readers consume it.
//!
//! A read at offset X only waits until the decoder has produced X+len bytes,
//! so a compressed member can be copied or played back while it is still
//! being decoded, and later reads (including seeking backwards) are served
//! from the temp file. Only the compressed bytes of that one member (plus
//! archive headers) are fetched from the remote service.

use crate::source::{RandomRead, pread, pwrite_all};
use parking_lot::{Condvar, Mutex};
use std::fs::File;
use std::io::{self, Write};
use std::sync::{Arc, Weak};

struct State {
    written: u64,
    done: bool,
    error: Option<String>,
}

pub struct Spool {
    size: u64,
    file: Arc<File>,
    state: Arc<(Mutex<State>, Condvar)>,
}

/// Writer handed to the decoder thread. Holds only a weak reference to the
/// spool, so dropping every reader cancels decoding.
pub struct SpoolWriter {
    file: Arc<File>,
    state: Arc<(Mutex<State>, Condvar)>,
    alive: Weak<File>,
    pos: u64,
}

impl Write for SpoolWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.alive.strong_count() <= 1 {
            // Only this writer holds the file: no readers left.
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "spool abandoned",
            ));
        }
        pwrite_all(&self.file, self.pos, buf)?;
        self.pos += buf.len() as u64;
        let (lock, cv) = &*self.state;
        lock.lock().written = self.pos;
        cv.notify_all();
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Spool {
    /// Start decoding on a background thread. `produce` writes the member's
    /// uncompressed bytes into the writer.
    pub fn start<F>(size: u64, name: String, produce: F) -> io::Result<Arc<Self>>
    where
        F: FnOnce(&mut SpoolWriter) -> crate::Result<()> + Send + 'static,
    {
        let file = Arc::new(tempfile::tempfile()?);
        let state = Arc::new((
            Mutex::new(State {
                written: 0,
                done: false,
                error: None,
            }),
            Condvar::new(),
        ));
        let spool = Arc::new(Spool {
            size,
            file: file.clone(),
            state: state.clone(),
        });
        let mut writer = SpoolWriter {
            file: file.clone(),
            state: state.clone(),
            alive: Arc::downgrade(&file),
            pos: 0,
        };
        drop(file);
        std::thread::Builder::new()
            .name(format!("spool:{name}"))
            .spawn(move || {
                let res = produce(&mut writer);
                let (lock, cv) = &*writer.state;
                let mut st = lock.lock();
                st.done = true;
                if let Err(e) = res {
                    tracing::warn!("decoding {name} failed: {e}");
                    st.error = Some(e.to_string());
                }
                cv.notify_all();
            })?;
        Ok(spool)
    }

    fn wait_for(&self, needed: u64) -> io::Result<()> {
        let (lock, cv) = &*self.state;
        let mut st = lock.lock();
        while st.written < needed && !st.done {
            cv.wait(&mut st);
        }
        if st.written < needed
            && let Some(e) = &st.error
        {
            return Err(io::Error::other(e.clone()));
        }
        Ok(())
    }
}

impl RandomRead for Spool {
    fn size(&self) -> u64 {
        self.size
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if offset >= self.size || buf.is_empty() {
            return Ok(0);
        }
        let end = (offset + buf.len() as u64).min(self.size);
        self.wait_for(end)?;
        let available = self.state.0.lock().written;
        if available <= offset {
            return Ok(0);
        }
        let n = (end.min(available) - offset) as usize;
        pread(&self.file, offset, &mut buf[..n])
    }
}
