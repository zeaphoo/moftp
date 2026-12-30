//! Chunked `pget`: planning, `.lftp-pget-status`, independent connections,
//! sequential merge and resume (T5.2 / T5.3, SPEC §5.6).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use moftp_core::error::{Error, Result};
use moftp_core::ProgressSink;
use tokio::io::{AsyncSeekExt, AsyncWriteExt, SeekFrom};
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::ops::common::{
    elapsed_since, link_cancel, local_size, map_cancel_error, resolve_local_target, resolve_remote,
    settings_read, short_read, transfer_file, transfer_file_mode, verify_sha256, with_retry,
    AsciiMode, CancelLink, LocalTarget, OverwritePlan, RetryPolicy, TempFile, TransferHook,
    TransferStats,
};
use crate::ops::{GetOpts, PgetOpts};
use crate::session::SessionManager;

/// Outcome of `pget`, including degradation and chunk count.
#[derive(Debug, Clone)]
pub struct PgetOutcome {
    pub stats: TransferStats,
    pub chunks: usize,
    pub degraded: bool,
}

/// Parsed representation of `<local>.lftp-pget-status` (SPEC §5.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgetStatus {
    pub version: u32,
    pub size: u64,
    pub nchunks: usize,
    pub done: Vec<u64>,
}

impl PgetStatus {
    pub fn path_for(local: &Path) -> PathBuf {
        PathBuf::from(format!("{}.lftp-pget-status", local.display()))
    }

    pub fn part_path_for(local: &Path, index: usize) -> PathBuf {
        PathBuf::from(format!("{}.moftp-part-{index}", local.display()))
    }

    pub fn new(size: u64, nchunks: usize) -> Self {
        Self {
            version: 1,
            size,
            nchunks,
            done: vec![0; nchunks],
        }
    }

    pub fn format(&self) -> String {
        let mut s = format!(
            "lftp-pget-status {}\nsize {}\nnchunks {}\n",
            self.version, self.size, self.nchunks
        );
        for (i, done) in self.done.iter().enumerate() {
            s.push_str(&format!("chunk {i} {done}\n"));
        }
        s
    }

    pub fn parse(text: &str) -> Result<Self> {
        let mut lines = text.lines().filter(|l| !l.trim().is_empty());
        let header = lines
            .next()
            .ok_or_else(|| Error::Path("empty pget status file".into()))?;
        let mut words = header.split_whitespace();
        if words.next() != Some("lftp-pget-status") {
            return Err(Error::Path("invalid pget status header".into()));
        }
        let version: u32 = words
            .next()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| Error::Path("invalid pget status version".into()))?;
        let mut size = None;
        let mut nchunks = None;
        let mut done = Vec::new();
        for line in lines {
            let mut w = line.split_whitespace();
            match w.next() {
                Some("size") => size = w.next().and_then(|s| s.parse().ok()),
                Some("nchunks") => nchunks = w.next().and_then(|s| s.parse::<usize>().ok()),
                Some("chunk") => {
                    let idx = w.next().and_then(|s| s.parse::<usize>().ok());
                    let bytes = w.next().and_then(|s| s.parse::<u64>().ok());
                    if let (Some(i), Some(b)) = (idx, bytes) {
                        if done.len() <= i {
                            done.resize(i + 1, 0);
                        }
                        done[i] = b;
                    }
                }
                _ => {}
            }
        }
        let size = size.ok_or_else(|| Error::Path("pget status missing size".into()))?;
        let nchunks = nchunks.ok_or_else(|| Error::Path("pget status missing nchunks".into()))?;
        done.resize(nchunks, 0);
        Ok(Self {
            version,
            size,
            nchunks,
            done,
        })
    }

    pub async fn read(path: &Path) -> Result<Option<Self>> {
        match tokio::fs::read_to_string(path).await {
            Ok(text) => Ok(Some(Self::parse(&text)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::Io(e)),
        }
    }

    /// Atomically replace the status file (write sibling `.tmp` + fsync + rename).
    pub async fn write_atomic(&self, path: &Path) -> Result<()> {
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let name = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "lftp-pget-status".into());
        let tmp = TempFile::sibling(dir, format!("{name}.tmp"));
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(tmp.path())
            .await
            .map_err(Error::Io)?;
        file.write_all(self.format().as_bytes())
            .await
            .map_err(Error::Io)?;
        tmp.commit(file, path).await
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Chunk {
    pub index: usize,
    pub start: u64,
    pub len: u64,
}

/// Plan chunks using u128 to avoid overflow on large files.
pub fn plan_chunks(size: u64, n: usize) -> Vec<Chunk> {
    let n = n.max(1) as u128;
    let size = size as u128;
    (0..n)
        .map(|i| {
            let start = (i * size / n) as u64;
            let end = ((i + 1) * size / n) as u64;
            Chunk {
                index: i as usize,
                start,
                len: end - start,
            }
        })
        .collect()
}

pub async fn pget(
    manager: &Arc<SessionManager>,
    remote: &str,
    opts: PgetOpts,
) -> Result<PgetOutcome> {
    // B1.2: protect the merged local target before downloading any chunks.
    let session = manager.current()?;
    let dest_setting = if opts.output.is_none() && opts.base.is_none() {
        let d = settings_read(&manager.settings()).string("xfer:destination-directory");
        (!d.is_empty()).then(|| PathBuf::from(d))
    } else {
        None
    };
    let local = resolve_local_target(
        &session,
        &resolve_remote(&session, remote).await,
        opts.output.as_deref(),
        opts.base.as_deref().or(dest_setting.as_deref()),
    )?;
    let plan = if !opts.continue_ && !opts.erase_target {
        let settings = settings_read(&manager.settings()).clone();
        Some(OverwritePlan::prepare(LocalTarget(local), &settings).await?)
    } else {
        None
    };
    let mut opts = opts;
    if let Some(plan) = &plan {
        opts.output = Some(plan.target.0.clone());
        opts.base = None;
    }
    let result = pget_inner(manager, remote, opts).await;
    match result {
        Ok(outcome) => {
            if let Some(plan) = plan {
                plan.on_success().await?;
            }
            Ok(outcome)
        }
        Err(e) => {
            if let Some(plan) = plan {
                plan.on_failure().await;
            }
            Err(e)
        }
    }
}

async fn pget_inner(
    manager: &Arc<SessionManager>,
    remote: &str,
    opts: PgetOpts,
) -> Result<PgetOutcome> {
    let start = Instant::now();
    let session = manager.current()?;
    manager.sync_rate_limiter();
    let cancel = manager.cancel_token().child_token();
    let _link: CancelLink = link_cancel(opts.cancel.clone(), cancel.clone());
    if cancel.is_cancelled() {
        return Err(Error::Aborted);
    }

    let remote_path = resolve_remote(&session, remote).await;
    let dest_setting = if opts.output.is_none() && opts.base.is_none() {
        let d = settings_read(&manager.settings()).string("xfer:destination-directory");
        if d.is_empty() {
            None
        } else {
            Some(PathBuf::from(d))
        }
    } else {
        None
    };
    let local = resolve_local_target(
        &session,
        &remote_path,
        opts.output.as_deref(),
        opts.base.as_deref().or(dest_setting.as_deref()),
    )?;

    if opts.erase_target {
        match tokio::fs::remove_file(&local).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::Io(e)),
        }
    }

    let caps = session.fs.caps();
    let (requested_n, min_chunk_size, verify, policy) = {
        let shared = manager.settings();
        let s = settings_read(&shared);
        (
            opts.pget_n
                .unwrap_or_else(|| s.int("pget:default-n").max(1) as usize),
            s.int("pget:min-chunk-size").max(1) as u64,
            s.bool("xfer:verify"),
            RetryPolicy::from_settings(&s),
        )
    };
    let size = match session.fs.size(&remote_path).await {
        Ok(s) => s,
        Err(_) if !caps.size => {
            return degrade(
                manager,
                remote,
                &opts,
                &cancel,
                start,
                "remote size unavailable",
            )
            .await;
        }
        Err(e) => return Err(e),
    };

    let capped_n = ((size / min_chunk_size).max(1) as usize).min(requested_n.max(1));
    if !caps.parallel || !caps.rest_download || capped_n <= 1 || opts.ascii || size == 0 {
        let reason = if !caps.parallel {
            "backend does not support parallel connections"
        } else if !caps.rest_download {
            "backend does not support REST download"
        } else if opts.ascii {
            "ASCII mode"
        } else {
            "file too small for chunking"
        };
        return degrade(manager, remote, &opts, &cancel, start, reason).await;
    }

    let chunks = plan_chunks(size, capped_n);
    let status_path = PgetStatus::path_for(&local);
    let part_paths: Vec<PathBuf> = (0..capped_n)
        .map(|i| PgetStatus::part_path_for(&local, i))
        .collect();

    let mut status = PgetStatus::read(&status_path).await?;
    if opts.continue_ && status.is_none() {
        return Err(Error::Path(format!(
            "pget -c: no status file found for {}",
            local.display()
        )));
    }
    let status_valid = status
        .as_ref()
        .is_some_and(|s| s.version == 1 && s.size == size && s.nchunks == capped_n);
    if !opts.continue_ || !status_valid {
        if status.is_some() {
            if opts.continue_ {
                tracing::warn!("pget status size/chunk count mismatch; restarting from scratch");
            }
            cleanup_parts_and_status(&part_paths, &status_path).await;
        }
        status = None;
    }

    let mut done = vec![0u64; capped_n];
    if let Some(s) = status {
        done = s.done;
    }
    for (i, chunk) in chunks.iter().enumerate() {
        let actual = local_size(&part_paths[i]).await.unwrap_or(0);
        done[i] = done[i].min(actual).min(chunk.len);
        if actual > done[i] {
            let file = tokio::fs::OpenOptions::new()
                .write(true)
                .open(&part_paths[i])
                .await
                .map_err(Error::Io)?;
            file.set_len(done[i]).await.map_err(Error::Io)?;
        }
    }

    let status_state = Arc::new(Mutex::new(StatusState {
        path: status_path.clone(),
        status: PgetStatus {
            version: 1,
            size,
            nchunks: capped_n,
            done: done.clone(),
        },
        last_write: Instant::now(),
    }));
    status_state.lock().await.flush().await?;

    let limiter = manager.session_rate_limiter();
    let progress = manager.progress();
    let mut set = JoinSet::new();

    for chunk in &chunks {
        let done_i = done[chunk.index];
        if done_i >= chunk.len {
            continue;
        }
        let manager = Arc::clone(manager);
        let url = session.url.clone();
        let remote_path = remote_path.clone();
        let part_path = part_paths[chunk.index].clone();
        let status_state = Arc::clone(&status_state);
        let limiter = limiter.clone();
        let progress = Arc::clone(&progress);
        let cancel = cancel.clone();
        let policy = policy.clone();
        let chunk = *chunk;
        set.spawn(async move {
            let res = download_chunk(
                &manager,
                &url,
                &remote_path,
                &part_path,
                chunk,
                done_i,
                &status_state,
                &limiter,
                &progress,
                &policy,
                &cancel,
            )
            .await;
            (chunk.index, res)
        });
    }

    let mut first_err: Option<Error> = None;
    while let Some(joined) = set.join_next().await {
        let (idx, res) = match joined {
            Ok(v) => v,
            Err(e) => {
                first_err = Some(Error::Other(format!("pget chunk task panicked: {e}")));
                break;
            }
        };
        if let Err(e) = res {
            first_err = Some(map_cancel_error(e, &cancel));
            break;
        }
        let _ = idx;
    }
    if let Some(e) = first_err {
        set.abort_all();
        if cancel.is_cancelled() || matches!(e, Error::Aborted) {
            cleanup_parts_and_status(&part_paths, &status_path).await;
            return Err(Error::Aborted);
        }
        // Keep completed parts + status so `pget -c` can resume later.
        return Err(e);
    }

    // Sequential merge into a temp file and atomic rename.
    let merge_result = merge_chunks(
        &chunks,
        &part_paths,
        &local,
        size,
        verify,
        &session,
        &remote_path,
        &limiter,
        &progress,
        &cancel,
    )
    .await;

    match merge_result {
        Ok(()) => {
            cleanup_parts_and_status(&part_paths, &status_path).await;
            if opts.remove_source {
                session.fs.remove(&remote_path).await?;
            }
            Ok(PgetOutcome {
                stats: TransferStats {
                    bytes: size,
                    total: Some(size),
                    elapsed: elapsed_since(start),
                },
                chunks: capped_n,
                degraded: false,
            })
        }
        Err(e) => {
            if cancel.is_cancelled() || matches!(e, Error::Aborted) {
                cleanup_parts_and_status(&part_paths, &status_path).await;
                return Err(Error::Aborted);
            }
            Err(e)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn degrade(
    manager: &Arc<SessionManager>,
    remote: &str,
    opts: &PgetOpts,
    cancel: &CancellationToken,
    start: Instant,
    reason: &str,
) -> Result<PgetOutcome> {
    tracing::warn!("pget: {reason}; falling back to single connection");
    let session = manager.current()?;
    let remote_path = resolve_remote(&session, remote).await;
    let local = resolve_local_target(
        &session,
        &remote_path,
        opts.output.as_deref(),
        opts.base.as_deref(),
    )?;
    let status_path = PgetStatus::path_for(&local);
    let _ = tokio::fs::remove_file(&status_path).await;
    let stats = crate::ops::single::get_direct(
        manager,
        remote,
        GetOpts {
            output: opts.output.clone(),
            base: opts.base.clone(),
            continue_: opts.continue_,
            remove_source: opts.remove_source,
            erase_target: false,
            ascii: opts.ascii,
            cancel: cancel.clone(),
            ..Default::default()
        },
    )
    .await?;
    let _ = start;
    Ok(PgetOutcome {
        stats,
        chunks: 1,
        degraded: true,
    })
}

struct StatusState {
    path: PathBuf,
    status: PgetStatus,
    last_write: Instant,
}

impl StatusState {
    async fn update(&mut self, index: usize, done: u64, force: bool) -> Result<()> {
        if self.status.done[index] == done && !force {
            return Ok(());
        }
        self.status.done[index] = done;
        if force || self.last_write.elapsed() >= Duration::from_millis(200) {
            self.flush().await?;
        }
        Ok(())
    }

    async fn flush(&mut self) -> Result<()> {
        self.status.write_atomic(&self.path).await?;
        self.last_write = Instant::now();
        Ok(())
    }
}

struct ChunkHook {
    index: usize,
    base_done: u64,
    last_recorded: AtomicU64,
    state: Arc<Mutex<StatusState>>,
}

#[async_trait]
impl TransferHook for ChunkHook {
    async fn on_bytes(&self, _delta: u64, total_bytes: u64) -> Result<()> {
        if total_bytes.saturating_sub(self.last_recorded.load(Ordering::Relaxed)) >= 256 * 1024 {
            self.last_recorded.store(total_bytes, Ordering::Relaxed);
            self.state
                .lock()
                .await
                .update(self.index, self.base_done + total_bytes, false)
                .await?;
        }
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
async fn download_chunk(
    manager: &Arc<SessionManager>,
    url: &moftp_core::ConnectionUrl,
    remote: &str,
    part_path: &Path,
    chunk: Chunk,
    _done: u64,
    status_state: &Arc<Mutex<StatusState>>,
    limiter: &moftp_core::rate::RateLimiter,
    progress: &Arc<dyn ProgressSink>,
    policy: &RetryPolicy,
    cancel: &CancellationToken,
) -> Result<u64> {
    // Each chunk gets its own independently authenticated session.
    let independent = manager.connect_session(url).await?;
    let fs = Arc::clone(&independent.fs);
    let label = format!(
        "pget {} part {}",
        part_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("chunk"),
        chunk.index
    );
    let result = with_retry(policy, cancel, |attempt| {
        let fs = Arc::clone(&fs);
        let part_path = part_path.to_path_buf();
        let status_state = Arc::clone(status_state);
        let limiter = limiter.clone();
        let progress = Arc::clone(progress);
        let label = label.clone();
        let cancel = cancel.clone();
        async move {
            if cancel.is_cancelled() {
                return Err(Error::Aborted);
            }
            // Recompute the offset on every retry from the actual part file.
            let actual = local_size(&part_path).await.unwrap_or(0);
            let mut offset = actual.min(chunk.len);
            if attempt > 0 {
                let _ = fs.reconnect().await;
            }
            let mut file = tokio::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&part_path)
                .await
                .map_err(Error::Io)?;
            if actual > offset {
                file.set_len(offset).await.map_err(Error::Io)?;
            }
            if offset == chunk.len {
                status_state
                    .lock()
                    .await
                    .update(chunk.index, offset, true)
                    .await?;
                return Ok(offset);
            }
            file.seek(SeekFrom::Start(offset))
                .await
                .map_err(Error::Io)?;
            let len = chunk.len - offset;
            let reader = fs
                .read_range(remote, chunk.start + offset, Some(len))
                .await?;
            let hook = ChunkHook {
                index: chunk.index,
                base_done: offset,
                last_recorded: AtomicU64::new(0),
                state: Arc::clone(&status_state),
            };
            let res = transfer_file_mode(
                reader,
                &mut file,
                &label,
                Some(len),
                &limiter,
                &progress,
                &cancel,
                &hook,
                AsciiMode::Binary,
            )
            .await;
            let written = match res {
                Ok(n) => n,
                Err(e) => {
                    let _ = file.flush().await;
                    return Err(map_cancel_error(e, &cancel));
                }
            };
            file.flush().await.map_err(Error::Io)?;
            file.sync_all().await.map_err(Error::Io)?;
            offset += written;
            if written != len {
                status_state
                    .lock()
                    .await
                    .update(chunk.index, offset, true)
                    .await?;
                return Err(short_read("pget chunk"));
            }
            status_state
                .lock()
                .await
                .update(chunk.index, offset, true)
                .await?;
            Ok(offset)
        }
    })
    .await
    .map_err(|e| map_cancel_error(e, cancel));
    let _ = independent.fs.close().await;
    result
}

#[allow(clippy::too_many_arguments)]
async fn merge_chunks(
    chunks: &[Chunk],
    part_paths: &[PathBuf],
    local: &Path,
    size: u64,
    verify: bool,
    session: &Arc<crate::session::Session>,
    remote: &str,
    limiter: &moftp_core::rate::RateLimiter,
    progress: &Arc<dyn ProgressSink>,
    cancel: &CancellationToken,
) -> Result<()> {
    let (mut temp, mut out) = TempFile::create(local).await?;
    let label = format!("pget {}", local.display());
    progress.start(&label, Some(size));
    for (chunk, part) in chunks.iter().zip(part_paths) {
        let mut file = tokio::fs::File::open(part).await.map_err(Error::Io)?;
        file.seek(SeekFrom::Start(0)).await.map_err(Error::Io)?;
        let copied = match transfer_file(
            Box::pin(file),
            &mut out,
            &label,
            Some(chunk.len),
            limiter,
            progress,
            cancel,
        )
        .await
        {
            Ok(n) => n,
            Err(e) => {
                progress.finish(&label, false);
                temp.cleanup().await;
                return Err(map_cancel_error(e, cancel));
            }
        };
        if copied != chunk.len {
            progress.finish(&label, false);
            temp.cleanup().await;
            return Err(short_read("pget part"));
        }
    }
    if let Err(e) = temp.commit(out, local).await {
        progress.finish(&label, false);
        return Err(e);
    }
    progress.finish(&label, true);
    let actual = local_size(local).await?;
    if actual != size {
        return Err(Error::Other(format!(
            "pget merged size mismatch: {actual} != {size}"
        )));
    }
    if verify && session.fs.caps().size {
        if let Err(e) = verify_sha256(&session.fs, remote, local).await {
            let _ = tokio::fs::remove_file(local).await;
            return Err(e);
        }
    }
    Ok(())
}

async fn cleanup_parts_and_status(part_paths: &[PathBuf], status_path: &Path) {
    for p in part_paths {
        let _ = tokio::fs::remove_file(p).await;
    }
    let _ = tokio::fs::remove_file(status_path).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_roundtrip() {
        let mut status = PgetStatus::new(1_048_576, 4);
        status.done = vec![262_144, 262_144, 0, 131_072];
        let text = status.format();
        assert_eq!(
            text,
            "lftp-pget-status 1\nsize 1048576\nnchunks 4\nchunk 0 262144\nchunk 1 262144\nchunk 2 0\nchunk 3 131072\n"
        );
        assert_eq!(PgetStatus::parse(&text).unwrap(), status);
        assert!(PgetStatus::parse("bad header\n").is_err());
    }

    #[test]
    fn plan_chunks_partitions_exactly() {
        let chunks = plan_chunks(101, 4);
        assert_eq!(
            chunks.iter().map(|c| (c.start, c.len)).collect::<Vec<_>>(),
            vec![(0, 25), (25, 25), (50, 25), (75, 26)]
        );
        assert_eq!(chunks.iter().map(|c| c.len).sum::<u64>(), 101);
        assert_eq!(plan_chunks(10, 100).len(), 100);
    }
}
