//! CloudMount core: a platform-independent virtual file system that exposes
//! remote services (AllDebrid, Google Drive, GitHub, ...) as a directory tree,
//! with archive browsing (ZIP / 7z / RAR) and streaming reads backed by HTTP
//! range requests and a shared block cache.
//!
//! The Windows mount layer (WinFsp) lives in the `cloudmount` binary crate and
//! only talks to [`vfs::Vfs`]. Everything in this crate builds and is tested on
//! any OS.
//!
//! Threading model: the public `Vfs` API is *synchronous* and must be called
//! from ordinary OS threads (WinFsp dispatcher threads, CLI main thread,
//! spool threads) — never from inside a tokio task. Internally it drives an
//! owned tokio runtime with `block_on`.

pub mod archive;
pub mod config;
pub mod engine;
pub mod error;
pub mod providers;
pub mod source;
pub mod spool;
pub mod util;
pub mod vfs;

pub use config::Config;
pub use error::{Error, Result};
pub use vfs::{Meta, Node, Vfs};
