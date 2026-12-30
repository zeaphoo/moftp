//! Self-contained test harness backed by `LocalFs`, with capability overrides
//! and fault injection through `SessionManager::set_fs_factory`.

#![allow(dead_code)]

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use moftp_core::error::{Error, Result};
use moftp_core::fs::{BoxReader, RemoteFs};
use moftp_core::local::LocalFs;
use moftp_core::settings::Settings;
use moftp_core::types::{Caps, ConnectionUrl, Entry, Protocol};
use moftp_core::SilentProgress;
use moftp_transfer::{FsFactory, SessionManager, TransferOps};
use sha2::Digest;
use tempfile::TempDir;
use tokio::io::AsyncReadExt;

#[derive(Clone, Default)]
pub struct CapsPatch {
    pub rest_download: Option<bool>,
    pub rest_upload: Option<bool>,
    pub append: Option<bool>,
    pub parallel: Option<bool>,
    pub size: Option<bool>,
}

pub type ReadFaultPredicate = Box<dyn Fn(u64, Option<u64>) -> bool + Send>;

#[derive(Default)]
pub struct FaultState {
    pub read_offsets: Vec<(u64, Option<u64>)>,
    pub write_offsets: Vec<u64>,
    pub connections: usize,
    pub list_calls: usize,
    pub fail_read_times: usize,
    pub fail_write_times: usize,
    /// Inject a retryable error for the first `fail_read_times` matching reads.
    pub fail_read_predicate: Option<ReadFaultPredicate>,
    /// Truncate the next `read_range` stream to this many bytes (simulates a
    /// mid-transfer data-channel disconnect with partial content).
    pub truncate_read_to: Option<u64>,
    /// Paths (matched as substrings) where `list`/`stat` fail with 550.
    pub noaccess_list_paths: Vec<String>,
    /// Entry paths (matched as substrings) reported with no read permission.
    pub noaccess_entries: Vec<String>,
}

impl FaultState {
    pub fn take_read_fault(&mut self, offset: u64, limit: Option<u64>) -> Option<Error> {
        self.read_offsets.push((offset, limit));
        if self.fail_read_times == 0 {
            return None;
        }
        let matches = self
            .fail_read_predicate
            .as_ref()
            .is_none_or(|p| p(offset, limit));
        if matches {
            self.fail_read_times -= 1;
            Some(Error::Io(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "injected read fault",
            )))
        } else {
            None
        }
    }

    pub fn take_write_fault(&mut self, offset: u64) -> Option<Error> {
        self.write_offsets.push(offset);
        if self.fail_write_times > 0 {
            self.fail_write_times -= 1;
            return Some(Error::Io(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "injected write fault",
            )));
        }
        None
    }
}

pub struct RecordingFs {
    inner: LocalFs,
    patch: CapsPatch,
    faults: Arc<Mutex<FaultState>>,
}

impl RecordingFs {
    pub fn new(inner: LocalFs, patch: CapsPatch, faults: Arc<Mutex<FaultState>>) -> Self {
        Self {
            inner,
            patch,
            faults,
        }
    }
}

#[async_trait]
impl RemoteFs for RecordingFs {
    fn url(&self) -> &ConnectionUrl {
        self.inner.url()
    }

    fn caps(&self) -> Caps {
        let mut caps = self.inner.caps();
        if let Some(v) = self.patch.rest_download {
            caps.rest_download = v;
        }
        if let Some(v) = self.patch.rest_upload {
            caps.rest_upload = v;
        }
        if let Some(v) = self.patch.append {
            caps.append = v;
        }
        if let Some(v) = self.patch.parallel {
            caps.parallel = v;
        }
        if let Some(v) = self.patch.size {
            caps.size = v;
        }
        caps
    }

    async fn pwd(&self) -> Result<String> {
        self.inner.pwd().await
    }
    async fn cwd(&self, path: &str) -> Result<String> {
        self.inner.cwd(path).await
    }
    async fn cdup(&self) -> Result<String> {
        self.inner.cdup().await
    }
    async fn list(&self, path: Option<&str>) -> Result<Vec<Entry>> {
        {
            let mut faults = self.faults.lock().unwrap();
            faults.list_calls += 1;
            if let Some(p) = path {
                if faults
                    .noaccess_list_paths
                    .iter()
                    .any(|denied| p.contains(denied.as_str()))
                {
                    return Err(Error::Remote(format!("550 Permission denied: {p}")));
                }
            }
        }
        let mut entries = self.inner.list(path).await?;
        {
            let faults = self.faults.lock().unwrap();
            for entry in &mut entries {
                if faults
                    .noaccess_entries
                    .iter()
                    .any(|bad| entry.path.contains(bad.as_str()))
                {
                    entry.perms = Some(0o100000); // no read bits
                }
            }
        }
        Ok(entries)
    }
    async fn stat(&self, path: &str) -> Result<Entry> {
        {
            let faults = self.faults.lock().unwrap();
            if faults
                .noaccess_list_paths
                .iter()
                .any(|denied| path.contains(denied.as_str()))
            {
                return Err(Error::Remote(format!("550 Permission denied: {path}")));
            }
        }
        self.inner.stat(path).await
    }
    async fn mkdir(&self, path: &str, parents: bool) -> Result<()> {
        self.inner.mkdir(path, parents).await
    }
    async fn rmdir(&self, path: &str) -> Result<()> {
        self.inner.rmdir(path).await
    }
    async fn remove(&self, path: &str) -> Result<()> {
        self.inner.remove(path).await
    }
    async fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.inner.rename(from, to).await
    }
    async fn chmod(&self, path: &str, mode: u32) -> Result<()> {
        self.inner.chmod(path, mode).await
    }
    async fn chown(&self, path: &str, uid: Option<u32>, gid: Option<u32>) -> Result<()> {
        self.inner.chown(path, uid, gid).await
    }
    async fn symlink(&self, target: &str, link: &str) -> Result<()> {
        self.inner.symlink(target, link).await
    }
    async fn readlink(&self, path: &str) -> Result<String> {
        self.inner.readlink(path).await
    }
    async fn size(&self, path: &str) -> Result<u64> {
        self.inner.size(path).await
    }
    async fn mdtm(&self, path: &str) -> Result<Option<DateTime<Utc>>> {
        self.inner.mdtm(path).await
    }

    async fn read_range(&self, path: &str, offset: u64, limit: Option<u64>) -> Result<BoxReader> {
        {
            let mut faults = self.faults.lock().unwrap();
            if let Some(e) = faults.take_read_fault(offset, limit) {
                return Err(e);
            }
        }
        let reader = self.inner.read_range(path, offset, limit).await?;
        let truncate = { self.faults.lock().unwrap().truncate_read_to.take() };
        Ok(match truncate {
            Some(n) => Box::pin(reader.take(n)),
            None => reader,
        })
    }

    async fn write_from(&self, path: &str, offset: u64, reader: BoxReader) -> Result<u64> {
        {
            let mut faults = self.faults.lock().unwrap();
            if let Some(e) = faults.take_write_fault(offset) {
                return Err(e);
            }
        }
        self.inner.write_from(path, offset, reader).await
    }

    async fn raw_command(&self, cmd: &str) -> Result<String> {
        self.inner.raw_command(cmd).await
    }
    async fn noop(&self) -> Result<()> {
        self.inner.noop().await
    }
    async fn close(&self) -> Result<()> {
        self.inner.close().await
    }
    async fn reconnect(&self) -> Result<()> {
        self.inner.reconnect().await
    }
}

pub struct Fixture {
    pub remote: TempDir,
    pub local: TempDir,
    pub manager: Arc<SessionManager>,
    pub ops: TransferOps,
    pub faults: Arc<Mutex<FaultState>>,
    pub url: ConnectionUrl,
}

impl Fixture {
    pub async fn new(patch: CapsPatch) -> Self {
        let remote = tempfile::tempdir().unwrap();
        let local = tempfile::tempdir().unwrap();
        let mut settings = Settings::default();
        settings
            .set_str("net:reconnect-interval-base", "0.005")
            .unwrap();
        settings
            .set_str("net:reconnect-interval-multiplier", "1")
            .unwrap();
        settings
            .set_str("net:reconnect-interval-max", "0.01")
            .unwrap();
        settings.set_str("net:max-retries", "0").unwrap();
        let manager = Arc::new(SessionManager::new(
            Arc::new(std::sync::RwLock::new(settings)),
            Arc::new(SilentProgress),
        ));
        let url = ConnectionUrl {
            protocol: Protocol::File,
            user: None,
            password: None,
            host: "localhost".into(),
            port: None,
            path: Some(remote.path().to_string_lossy().into_owned()),
        };
        let faults = Arc::new(Mutex::new(FaultState::default()));
        let factory_faults = Arc::clone(&faults);
        let factory: FsFactory = Arc::new(move |url, _settings| {
            let faults = Arc::clone(&factory_faults);
            let patch = patch.clone();
            Box::pin(async move {
                faults.lock().unwrap().connections += 1;
                let fs = LocalFs::new(url);
                Ok(Arc::new(RecordingFs::new(fs, patch, faults)) as moftp_core::DynFs)
            })
        });
        manager.set_fs_factory(factory);
        let session = manager.open(&url).await.unwrap();
        *session.lcwd.write().await = local.path().to_path_buf();
        let ops = manager.ops();
        Self {
            remote,
            local,
            manager,
            ops,
            faults,
            url,
        }
    }

    pub fn set_settings(&self, key: &str, value: &str) {
        self.manager
            .settings()
            .write()
            .unwrap()
            .set_str(key, value)
            .unwrap();
    }

    pub fn remote_file(&self, name: &str) -> PathBuf {
        self.remote.path().join(name)
    }

    pub fn local_file(&self, name: &str) -> PathBuf {
        self.local.path().join(name)
    }

    pub fn write_remote(&self, name: &str, data: &[u8]) {
        let path = self.remote_file(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, data).unwrap();
    }

    pub fn read_remote(&self, name: &str) -> Vec<u8> {
        std::fs::read(self.remote_file(name)).unwrap()
    }

    pub fn read_local(&self, name: &str) -> Vec<u8> {
        std::fs::read(self.local_file(name)).unwrap()
    }

    pub fn faults(&self) -> std::sync::MutexGuard<'_, FaultState> {
        self.faults.lock().unwrap()
    }
}

pub fn data(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| ((i * 37 + (i >> 8) * 13) % 251) as u8)
        .collect()
}

/// Assert no `.moftp-tmp-*`, `.moftp-part-*` or `.lftp-pget-status` files remain.
pub fn assert_no_temp_files(dir: &Path) {
    let entries: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    for name in &entries {
        assert!(
            !name.starts_with(".moftp-tmp-")
                && !name.starts_with(".moftp-part-")
                && !name.ends_with(".lftp-pget-status")
                && !name.ends_with(".lftp-pget-status.tmp"),
            "leftover temporary file in {}: {name} (all: {entries:?})",
            dir.display()
        );
    }
}

pub async fn sha256(path: &Path) -> String {
    let mut hasher = sha2::Sha256::new();
    let mut file = tokio::fs::File::open(path).await.unwrap();
    let mut buf = vec![0u8; 8192];
    loop {
        let n = file.read(&mut buf).await.unwrap();
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    moftp_transfer::ops::hex_digest(&hasher.finalize())
}
