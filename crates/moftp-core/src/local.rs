use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex as StdMutex;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use crate::error::{Error, Result};
use crate::fs::{BoxReader, RemoteFs};
use crate::path::{basename, dirname, join_remote, normalize_remote};
use crate::types::{Caps, ConnectionUrl, Entry, EntryKind};

pub struct LocalFs {
    url: ConnectionUrl,
    cwd: StdMutex<String>,
    closed: AtomicBool,
    seq: AtomicU64,
}

impl LocalFs {
    pub fn new(url: ConnectionUrl) -> Self {
        let cwd = url.path.clone().unwrap_or_else(|| "/".into());
        Self {
            url,
            cwd: StdMutex::new(normalize_remote(&cwd)),
            closed: AtomicBool::new(false),
            seq: AtomicU64::new(0),
        }
    }

    fn cwd_raw(&self) -> String {
        self.cwd.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn ensure_open(&self) -> Result<()> {
        if self.closed.load(Ordering::Relaxed) {
            Err(Error::NotConnected("local connection closed".into()))
        } else {
            Ok(())
        }
    }

    pub fn to_disk(&self, path: &str) -> PathBuf {
        let full = join_remote(&self.cwd_raw(), path);
        crate::path::expand_tilde(&full)
    }

    fn entry_from_disk(path: &str, meta: &std::fs::Metadata) -> Entry {
        let kind = if meta.file_type().is_symlink() {
            EntryKind::Link
        } else if meta.is_dir() {
            EntryKind::Dir
        } else {
            EntryKind::File
        };
        #[cfg(unix)]
        let perms = {
            use std::os::unix::fs::MetadataExt;
            Some(meta.mode())
        };
        #[cfg(not(unix))]
        let perms = None;
        let modified = meta.modified().ok().and_then(|t| {
            t.duration_since(std::time::UNIX_EPOCH)
                .ok()
                .and_then(|d| DateTime::<Utc>::from_timestamp(d.as_secs() as i64, d.subsec_nanos()))
        });
        Entry {
            name: basename(path),
            path: path.to_string(),
            kind,
            size: Some(meta.len()),
            modified,
            perms,
            link_target: None,
            raw: None,
        }
    }
}

fn path_err(e: std::io::Error, path: &str) -> Error {
    match e.kind() {
        std::io::ErrorKind::NotFound
        | std::io::ErrorKind::NotADirectory
        | std::io::ErrorKind::InvalidInput => Error::Path(format!("{path}: {e}")),
        std::io::ErrorKind::PermissionDenied => Error::PermissionDenied(format!("{path}: {e}")),
        _ => Error::Io(e),
    }
}

#[async_trait]
impl RemoteFs for LocalFs {
    fn url(&self) -> &ConnectionUrl {
        &self.url
    }

    fn caps(&self) -> Caps {
        Caps {
            mlsd: true,
            rest_download: true,
            rest_upload: true,
            append: true,
            size: true,
            mdtm: true,
            chmod: true,
            chown: true,
            symlink: true,
            utf8: true,
            tls: false,
            parallel: true,
            raw_command: false,
        }
    }

    async fn pwd(&self) -> Result<String> {
        self.ensure_open()?;
        Ok(self.cwd_raw())
    }

    async fn cwd(&self, path: &str) -> Result<String> {
        self.ensure_open()?;
        let p = self.to_disk(path);
        let meta = tokio::fs::metadata(&p)
            .await
            .map_err(|e| path_err(e, path))?;
        if !meta.is_dir() {
            return Err(Error::Path(format!("not a directory: {path}")));
        }
        let canon = tokio::fs::canonicalize(&p)
            .await
            .map_err(|e| path_err(e, path))?;
        let new = canon.to_string_lossy().replace('\\', "/");
        *self.cwd.lock().unwrap_or_else(|e| e.into_inner()) = new.clone();
        Ok(new)
    }

    async fn cdup(&self) -> Result<String> {
        let cur = self.cwd_raw();
        if cur == "/" {
            return Err(Error::Path("/".into()));
        }
        RemoteFs::cwd(self, &dirname(&cur)).await
    }

    async fn list(&self, path: Option<&str>) -> Result<Vec<Entry>> {
        self.ensure_open()?;
        let (dir, display) = match path {
            Some(p) => (
                self.to_disk(p),
                normalize_remote(&join_remote(&self.cwd_raw(), p)),
            ),
            None => (self.to_disk("."), self.cwd_raw()),
        };
        let meta = tokio::fs::metadata(&dir)
            .await
            .map_err(|e| path_err(e, &display))?;
        if !meta.is_dir() {
            return Err(Error::Path(format!("not a directory: {display}")));
        }
        let mut entries = Vec::new();
        let mut rd = tokio::fs::read_dir(&dir)
            .await
            .map_err(|e| path_err(e, &display))?;
        while let Some(e) = rd.next_entry().await.map_err(|e| path_err(e, &display))? {
            let name = e.file_name().to_string_lossy().into_owned();
            if name == "." || name == ".." {
                continue;
            }
            let full = normalize_remote(&format!("{}/{}", display.trim_end_matches('/'), name));
            let meta = tokio::fs::symlink_metadata(&full)
                .await
                .map_err(|e| path_err(e, &name))?;
            let mut entry = Self::entry_from_disk(&full, &meta);
            if entry.kind == EntryKind::Link {
                entry.link_target = tokio::fs::read_link(&full)
                    .await
                    .ok()
                    .map(|p| p.to_string_lossy().into_owned());
            }
            entries.push(entry);
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }

    async fn stat(&self, path: &str) -> Result<Entry> {
        self.ensure_open()?;
        let p = self.to_disk(path);
        let meta = tokio::fs::symlink_metadata(&p)
            .await
            .map_err(|e| path_err(e, path))?;
        let remote = normalize_remote(&join_remote(&self.cwd_raw(), path));
        let mut entry = Self::entry_from_disk(&remote, &meta);
        if entry.kind == EntryKind::Link {
            entry.link_target = tokio::fs::read_link(&p)
                .await
                .ok()
                .map(|t| t.to_string_lossy().into_owned());
        }
        Ok(entry)
    }

    async fn mkdir(&self, path: &str, parents: bool) -> Result<()> {
        self.ensure_open()?;
        let p = self.to_disk(path);
        if parents {
            tokio::fs::create_dir_all(&p)
                .await
                .map_err(|e| path_err(e, path))
        } else {
            tokio::fs::create_dir(&p)
                .await
                .map_err(|e| path_err(e, path))
        }
    }

    async fn rmdir(&self, path: &str) -> Result<()> {
        self.ensure_open()?;
        tokio::fs::remove_dir(self.to_disk(path))
            .await
            .map_err(|e| path_err(e, path))
    }

    async fn remove(&self, path: &str) -> Result<()> {
        self.ensure_open()?;
        let p = self.to_disk(path);
        let meta = tokio::fs::symlink_metadata(&p)
            .await
            .map_err(|e| path_err(e, path))?;
        if meta.is_dir() {
            return Err(Error::Path(format!("is a directory (use rmdir): {path}")));
        }
        tokio::fs::remove_file(&p)
            .await
            .map_err(|e| path_err(e, path))
    }

    async fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.ensure_open()?;
        tokio::fs::rename(self.to_disk(from), self.to_disk(to))
            .await
            .map_err(|e| path_err(e, from))
    }

    async fn chmod(&self, path: &str, mode: u32) -> Result<()> {
        self.ensure_open()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(self.to_disk(path), std::fs::Permissions::from_mode(mode))
                .await
                .map_err(|e| path_err(e, path))
        }
        #[cfg(not(unix))]
        {
            let _ = mode;
            Err(Error::Unsupported("chmod".into()))
        }
    }

    async fn chown(&self, path: &str, uid: Option<u32>, gid: Option<u32>) -> Result<()> {
        self.ensure_open()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::chown;
            let p = self.to_disk(path);
            tokio::task::spawn_blocking(move || chown(&p, uid, gid))
                .await
                .map_err(|e| Error::Other(e.to_string()))?
                .map_err(|e| path_err(e, path))
        }
        #[cfg(not(unix))]
        {
            let _ = (uid, gid);
            Err(Error::Unsupported("chown".into()))
        }
    }

    async fn symlink(&self, target: &str, link: &str) -> Result<()> {
        self.ensure_open()?;
        let link_path = self.to_disk(link);
        #[cfg(unix)]
        tokio::fs::symlink(target, &link_path)
            .await
            .map_err(|e| path_err(e, link))?;
        #[cfg(windows)]
        {
            use std::path::Path;
            let t = Path::new(target);
            if t.is_dir() {
                tokio::fs::symlink_dir(target, &link_path)
                    .await
                    .map_err(|e| path_err(e, link))?;
            } else {
                tokio::fs::symlink_file(target, &link_path)
                    .await
                    .map_err(|e| path_err(e, link))?;
            }
        }
        Ok(())
    }

    async fn readlink(&self, path: &str) -> Result<String> {
        self.ensure_open()?;
        tokio::fs::read_link(self.to_disk(path))
            .await
            .map(|p| p.to_string_lossy().into_owned())
            .map_err(|e| path_err(e, path))
    }

    async fn size(&self, path: &str) -> Result<u64> {
        self.ensure_open()?;
        let meta = tokio::fs::metadata(self.to_disk(path))
            .await
            .map_err(|e| path_err(e, path))?;
        if meta.is_dir() {
            return Err(Error::Path(format!("is a directory: {path}")));
        }
        Ok(meta.len())
    }

    async fn mdtm(&self, path: &str) -> Result<Option<DateTime<Utc>>> {
        self.ensure_open()?;
        Ok(Self::entry_from_disk(
            path,
            &tokio::fs::metadata(self.to_disk(path))
                .await
                .map_err(|e| path_err(e, path))?,
        )
        .modified)
    }

    async fn read_range(&self, path: &str, offset: u64, limit: Option<u64>) -> Result<BoxReader> {
        self.ensure_open()?;
        let mut file = tokio::fs::File::open(self.to_disk(path))
            .await
            .map_err(|e| path_err(e, path))?;
        file.seek(std::io::SeekFrom::Start(offset))
            .await
            .map_err(|e| path_err(e, path))?;
        let reader: BoxReader = match limit {
            Some(n) => Box::pin(file.take(n)),
            None => Box::pin(file),
        };
        Ok(reader)
    }

    async fn write_from(&self, path: &str, offset: u64, reader: BoxReader) -> Result<u64> {
        self.ensure_open()?;
        let p = self.to_disk(path);
        let tmp = if offset == 0 {
            // Write to a sibling temp file, sync, then atomically replace target.
            let name = format!(
                ".moftp-tmp-{}-{}",
                std::process::id(),
                self.seq.fetch_add(1, Ordering::Relaxed)
            );
            Some(p.with_file_name(name))
        } else {
            None
        };

        let target = tmp.clone().unwrap_or_else(|| p.clone());
        let mut file = tokio::fs::OpenOptions::new()
            .create(offset == 0)
            .write(true)
            .truncate(false)
            .open(&target)
            .await
            .map_err(|e| path_err(e, path))?;

        if offset > 0 {
            let len = file.metadata().await.map_err(|e| path_err(e, path))?.len();
            if offset > len {
                return Err(Error::Path(format!(
                    "resume offset {offset} exceeds target size {len}: {path}"
                )));
            }
            file.seek(std::io::SeekFrom::Start(offset))
                .await
                .map_err(|e| path_err(e, path))?;
        }

        let result = crate::rate::copy_limited(
            reader,
            &mut file,
            crate::rate::RateLimiter::default(),
            |_| {},
        )
        .await;
        let written: Result<u64> = match result {
            Ok(n) => {
                let flushed = file.flush().await;
                let synced = if flushed.is_ok() {
                    file.sync_all().await
                } else {
                    flushed
                };
                synced.map(|_| n).map_err(Error::Io)
            }
            Err(e) => Err(Error::Io(e)),
        };
        drop(file);

        if let Some(tmp) = tmp {
            if written.is_ok() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::{MetadataExt, PermissionsExt};
                    if let Ok(meta) = tokio::fs::metadata(&p).await {
                        let _ = tokio::fs::set_permissions(
                            &tmp,
                            std::fs::Permissions::from_mode(meta.mode() & 0o7777),
                        )
                        .await;
                    }
                }
                if let Err(e) = tokio::fs::rename(&tmp, &p).await {
                    let _ = tokio::fs::remove_file(&tmp).await;
                    return Err(path_err(e, path));
                }
            } else {
                let _ = tokio::fs::remove_file(&tmp).await;
            }
        }
        written
    }

    async fn raw_command(&self, cmd: &str) -> Result<String> {
        self.ensure_open()?;
        Err(Error::Unsupported(format!("local raw command '{cmd}'")))
    }

    async fn noop(&self) -> Result<()> {
        self.ensure_open()
    }

    async fn close(&self) -> Result<()> {
        self.closed.store(true, Ordering::Relaxed);
        Ok(())
    }

    async fn reconnect(&self) -> Result<()> {
        let cwd = self.url.path.clone().unwrap_or_else(|| "/".into());
        *self.cwd.lock().unwrap_or_else(|e| e.into_inner()) = normalize_remote(&cwd);
        self.closed.store(false, Ordering::Relaxed);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;
    use std::io::Cursor;

    fn local(root: &std::path::Path) -> LocalFs {
        LocalFs::new(ConnectionUrl {
            protocol: crate::Protocol::File,
            user: None,
            password: None,
            host: "localhost".into(),
            port: None,
            path: Some(root.to_string_lossy().into_owned()),
        })
    }

    #[tokio::test]
    async fn atomic_write_and_resume() {
        let dir = tempfile::tempdir().unwrap();
        let fs = local(dir.path());
        let data: Vec<u8> = (0..4096).map(|i| (i % 251) as u8).collect();

        let n = fs
            .write_from("a.bin", 0, Box::pin(Cursor::new(data.clone())))
            .await
            .unwrap();
        assert_eq!(n, 4096);
        assert_eq!(
            tokio::fs::read(dir.path().join("a.bin")).await.unwrap(),
            data
        );
        // No temp files left behind.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        // Simulate partial upload then resume at 2048.
        tokio::fs::write(dir.path().join("a.bin"), &data[..2048])
            .await
            .unwrap();
        let n = fs
            .write_from("a.bin", 2048, Box::pin(Cursor::new(data[2048..].to_vec())))
            .await
            .unwrap();
        assert_eq!(n, 2048);
        assert_eq!(
            tokio::fs::read(dir.path().join("a.bin")).await.unwrap(),
            data
        );
    }

    #[tokio::test]
    async fn resume_beyond_eof_is_error_and_cleans_temp() {
        let dir = tempfile::tempdir().unwrap();
        let fs = local(dir.path());
        let err = fs
            .write_from("x.bin", 10, Box::pin(Cursor::new(vec![1, 2, 3])))
            .await;
        assert!(matches!(err, Err(Error::Path(_))));
        assert!(!dir.path().join("x.bin").exists());
    }

    #[tokio::test]
    async fn close_and_reconnect() {
        let dir = tempfile::tempdir().unwrap();
        let fs = local(dir.path());
        fs.noop().await.unwrap();
        fs.close().await.unwrap();
        fs.close().await.unwrap();
        assert!(matches!(fs.pwd().await, Err(Error::NotConnected(_))));
        fs.reconnect().await.unwrap();
        assert_eq!(
            fs.pwd().await.unwrap(),
            dir.path().to_string_lossy().replace('\\', "/")
        );
    }

    #[tokio::test]
    async fn cdup_at_root_errors() {
        let fs = local(std::path::Path::new("/"));
        assert!(matches!(fs.cdup().await, Err(Error::Path(_))));
    }
}
