use std::any::Any;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};

use crate::error::Result;
use crate::types::{Caps, ConnectionUrl, Entry, Protocol};

pub use futures_util::future::BoxFuture;

/// Object-safe supertrait for boxed readers. `Any` allows transfer layers to
/// detect readers that own a protocol-level transfer stream needing explicit
/// finalization.
pub trait ReadAny: AsyncRead + Send + Unpin + Any {}
impl<T: AsyncRead + Send + Unpin + Any> ReadAny for T {}

pub type BoxReader = Pin<Box<dyn ReadAny>>;
pub type BoxWriter = Pin<Box<dyn AsyncWrite + Send + Unpin>>;

/// Optional completion hook for readers backed by a protocol transfer.
///
/// Calling [`finish`](Self::finish) after EOF finalizes the transfer and reads
/// the server's completion reply, avoiding a dropped-stream warning and making
/// transfer errors visible to the caller.
pub trait FinishableRead: AsyncRead + Send + Unpin {
    fn finish(&mut self) -> BoxFuture<'_, Result<()>>;
}

/// Protocol-agnostic remote filesystem. All commands and transfer operations
/// are implemented against this trait.
#[async_trait]
pub trait RemoteFs: Send + Sync + 'static {
    fn url(&self) -> &ConnectionUrl;
    fn protocol(&self) -> Protocol {
        self.url().protocol
    }
    fn caps(&self) -> Caps;

    async fn pwd(&self) -> Result<String>;
    async fn cwd(&self, path: &str) -> Result<String>;
    async fn cdup(&self) -> Result<String>;

    /// List a directory (None = current directory).
    async fn list(&self, path: Option<&str>) -> Result<Vec<Entry>>;

    /// Stat a single file or directory.
    async fn stat(&self, path: &str) -> Result<Entry>;

    async fn mkdir(&self, path: &str, parents: bool) -> Result<()>;
    async fn rmdir(&self, path: &str) -> Result<()>;
    async fn remove(&self, path: &str) -> Result<()>;
    async fn rename(&self, from: &str, to: &str) -> Result<()>;
    async fn chmod(&self, path: &str, mode: u32) -> Result<()>;
    async fn chown(&self, path: &str, uid: Option<u32>, gid: Option<u32>) -> Result<()>;
    async fn symlink(&self, target: &str, link: &str) -> Result<()>;
    async fn readlink(&self, path: &str) -> Result<String>;
    async fn size(&self, path: &str) -> Result<u64>;
    async fn mdtm(&self, path: &str) -> Result<Option<DateTime<Utc>>>;

    /// Open a readable stream starting at `offset`, optionally limited to `limit` bytes.
    async fn read_range(&self, path: &str, offset: u64, limit: Option<u64>) -> Result<BoxReader>;

    /// Write all bytes from `reader` to `path`, starting at `offset` (0 truncates).
    /// A non-zero `offset` implements resume (`reput`). Returns bytes written.
    async fn write_from(&self, path: &str, offset: u64, reader: BoxReader) -> Result<u64>;

    /// Send a raw protocol command (FTP `QUOTE` / `SITE`, SFTP `raw`).
    async fn raw_command(&self, cmd: &str) -> Result<String>;
    async fn noop(&self) -> Result<()>;
    async fn close(&self) -> Result<()>;

    /// Reconnect in place, preserving host credentials.
    async fn reconnect(&self) -> Result<()> {
        Err(crate::error::Error::Unsupported("reconnect".into()))
    }
}

/// Helper to read a small amount from a boxed reader (e.g. checksum verification).
pub async fn read_to_end_limited(r: BoxReader, max: u64) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    r.take(max).read_to_end(&mut buf).await?;
    Ok(buf)
}

pub type DynFs = Arc<dyn RemoteFs>;
