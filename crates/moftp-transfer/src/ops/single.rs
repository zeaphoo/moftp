//! Single-file transfers: `get`/`get1`/`reget` and `put`/`reput`
//! (T4.2 / T4.3, SPEC §5.4 / §5.5).

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use moftp_core::error::{Error, Result};
use moftp_core::path::basename;
use moftp_core::{DynFs, ProgressSink};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, SeekFrom};
use tokio_util::sync::CancellationToken;

use crate::ops::common::{
    elapsed_since, link_cancel, local_exists, local_size, map_cancel_error, resolve_local_target,
    resolve_remote, settings_read, short_read, transfer_file_mode, transfer_label, verify_sha256,
    with_retry, AsciiMode, CancelReader, LocalTarget, NoopHook, OverwritePlan, RemoteTarget,
    RetryPolicy, TempFile, TransferStats,
};
use crate::ops::{GetOpts, PgetOpts, PutOpts};
use crate::session::SessionManager;

/// `get` / `get1` / `reget` following the SPEC §5.4 decision table.
pub async fn get(
    manager: &Arc<SessionManager>,
    remote: &str,
    opts: GetOpts,
) -> Result<TransferStats> {
    if opts.pget_n.unwrap_or(0) > 1
        && opts.source_region.is_none()
        && opts.target_position.is_none()
        && !opts.ascii
    {
        let outcome = crate::ops::pget::pget(
            manager,
            remote,
            PgetOpts {
                output: opts.output.clone(),
                base: opts.base.clone(),
                continue_: opts.continue_,
                remove_source: opts.remove_source,
                erase_target: opts.erase_target,
                ascii: false,
                pget_n: opts.pget_n,
                cancel: opts.cancel.clone(),
            },
        )
        .await?;
        return Ok(TransferStats {
            bytes: outcome.stats.bytes,
            total: outcome.stats.total,
            elapsed: outcome.stats.elapsed,
        });
    }
    get_direct(manager, remote, opts).await
}

/// `get` without the `pget_n` upgrade (used by pget degradation).
pub(crate) async fn get_direct(
    manager: &Arc<SessionManager>,
    remote: &str,
    opts: GetOpts,
) -> Result<TransferStats> {
    let start = Instant::now();
    let session = manager.current()?;
    manager.sync_rate_limiter();
    let cancel = manager.cancel_token().child_token();
    let _link = link_cancel(opts.cancel.clone(), cancel.clone());
    if cancel.is_cancelled() {
        return Err(Error::Aborted);
    }

    let remote_path = resolve_remote(&session, remote).await;
    let (use_temp, verify, policy) = {
        let shared = manager.settings();
        let s = settings_read(&shared);
        (
            s.bool("xfer:use-temp-file"),
            s.bool("xfer:verify"),
            RetryPolicy::from_settings(&s),
        )
    };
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
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::Io(e)),
        }
    }

    // B1.2: protect existing local targets unless resuming or writing a region.
    let protect = !opts.erase_target
        && opts.source_region.is_none()
        && opts.target_position.is_none()
        && !(opts.continue_ && local_exists(&local).await);
    let plan = if protect {
        let settings = settings_read(&manager.settings()).clone();
        Some(OverwritePlan::prepare(LocalTarget(local.clone()), &settings).await?)
    } else {
        None
    };
    let local = plan
        .as_ref()
        .map_or_else(|| local.clone(), |p| p.target.0.clone());

    let total_r = if session.fs.caps().size {
        Some(session.fs.size(&remote_path).await?)
    } else {
        None
    };

    if opts.source_region.is_some() || opts.target_position.is_some() {
        let bytes = get_region(
            &session,
            &remote_path,
            &local,
            total_r,
            &opts,
            manager,
            &cancel,
        )
        .await?;
        if opts.remove_source {
            session.fs.remove(&remote_path).await?;
        }
        return Ok(TransferStats {
            bytes,
            total: Some(bytes),
            elapsed: elapsed_since(start),
        });
    }

    let limiter = manager.session_rate_limiter();
    let progress = manager.progress();
    let label = transfer_label(&format!("get {}", local.display()));
    let caps = session.fs.caps();

    let bytes = match with_retry(&policy, &cancel, |attempt| {
        let policy = policy.clone();
        let session = Arc::clone(&session);
        let cancel = cancel.clone();
        let limiter = limiter.clone();
        let progress = Arc::clone(&progress);
        let local = local.clone();
        let remote_path = remote_path.clone();
        let label = label.clone();
        let opts = opts.clone();
        let caps = caps.clone();
        async move {
            get_attempt(
                &session,
                &remote_path,
                &local,
                &label,
                &opts,
                &caps,
                &policy,
                use_temp,
                verify,
                &limiter,
                &progress,
                &cancel,
                attempt,
            )
            .await
        }
    })
    .await
    {
        Ok(n) => n,
        Err(e) => {
            if let Some(plan) = plan {
                plan.on_failure().await;
            }
            return Err(map_cancel_error(e, &cancel));
        }
    };
    if let Some(plan) = plan {
        plan.on_success().await?;
    }

    if opts.remove_source {
        session.fs.remove(&remote_path).await?;
    }
    Ok(TransferStats {
        bytes,
        total: total_r,
        elapsed: elapsed_since(start),
    })
}

#[allow(clippy::too_many_arguments)]
async fn get_attempt(
    session: &Arc<crate::session::Session>,
    remote: &str,
    local: &Path,
    label: &str,
    opts: &GetOpts,
    caps: &moftp_core::Caps,
    policy: &RetryPolicy,
    use_temp: bool,
    verify: bool,
    limiter: &moftp_core::rate::RateLimiter,
    progress: &Arc<dyn ProgressSink>,
    cancel: &CancellationToken,
    attempt: usize,
) -> Result<u64> {
    if cancel.is_cancelled() {
        return Err(Error::Aborted);
    }
    let fs = &session.fs;
    let r = if caps.size {
        Some(fs.size(remote).await?)
    } else {
        None
    };
    let l = local_size(local).await?;
    let exists = local_exists(local).await;
    let ascii = if opts.ascii {
        AsciiMode::Download
    } else {
        AsciiMode::Binary
    };

    if !opts.overwrite_in_place {
        if let Some(r) = r {
            if l == r && (exists || l > 0) {
                tracing::info!("already downloaded: {remote} ({l} bytes)");
                return Ok(0);
            }
            if l > r {
                return Err(Error::Path(format!(
                    "local file is larger than remote: {remote} (local {l} > remote {r})"
                )));
            }
        }
    }

    // SPEC §5.4: `caps.rest_download` × `0 < L < R` -> resume from L.
    if !opts.overwrite_in_place && caps.rest_download && exists && r.is_some_and(|r| l > 0 && l < r)
    {
        let len = r.unwrap() - l;
        if attempt > 0 {
            let _ = fs.reconnect().await;
        }
        let reader = fs.read_range(remote, l, Some(len)).await?;
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(local)
            .await
            .map_err(Error::Io)?;
        file.seek(SeekFrom::Start(l)).await.map_err(Error::Io)?;
        let written = transfer_file_mode(
            reader,
            &mut file,
            label,
            if ascii == AsciiMode::Binary {
                Some(len)
            } else {
                None
            },
            limiter,
            progress,
            cancel,
            &NoopHook,
            ascii,
        )
        .await
        .map_err(|e| map_cancel_error(e, cancel))?;
        file.flush().await.map_err(Error::Io)?;
        if ascii == AsciiMode::Binary && written != len {
            return Err(short_read("download"));
        }
        return Ok(written);
    }

    // `caps.rest_download == false` with a partial local file.
    if !opts.overwrite_in_place && !caps.rest_download && exists && l > 0 {
        if policy.max_retries > 0 {
            tracing::warn!(
                "REST not supported for {remote}; restarting full download (net:max-retries > 0)"
            );
        } else {
            return Err(Error::Unsupported(format!(
                "REST not supported for {remote}"
            )));
        }
    }

    // Full download: temporary sibling file + atomic rename.
    let reader = fs.read_range(remote, 0, None).await?;
    let expected = if ascii == AsciiMode::Binary { r } else { None };
    let written = if use_temp {
        let (mut temp, mut file) = TempFile::create(local).await?;
        let res = transfer_file_mode(
            reader, &mut file, label, expected, limiter, progress, cancel, &NoopHook, ascii,
        )
        .await;
        let written = match res {
            Ok(n) => n,
            Err(e) => {
                // With `-c`, preserve any partial data as the local target so
                // a subsequent `get -c` can resume via REST/seek (SPEC §5.4).
                let partial =
                    opts.continue_ && file.metadata().await.map(|m| m.len() > 0).unwrap_or(false);
                if partial {
                    let _ = temp.commit(file, local).await;
                } else {
                    temp.cleanup().await;
                }
                return Err(map_cancel_error(e, cancel));
            }
        };
        if expected.is_some_and(|e| written != e) {
            if opts.continue_ && written > 0 {
                let _ = temp.commit(file, local).await;
            } else {
                temp.cleanup().await;
            }
            return Err(short_read("download"));
        }
        temp.commit(file, local).await?;
        written
    } else {
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(local)
            .await
            .map_err(Error::Io)?;
        let res = transfer_file_mode(
            reader, &mut file, label, expected, limiter, progress, cancel, &NoopHook, ascii,
        )
        .await;
        let written = res.map_err(|e| map_cancel_error(e, cancel))?;
        file.flush().await.map_err(Error::Io)?;
        if expected.is_some_and(|e| written != e) {
            return Err(short_read("download"));
        }
        written
    };

    if verify && r.is_some() && ascii == AsciiMode::Binary {
        if let Err(e) = verify_sha256(fs, remote, local).await {
            let _ = tokio::fs::remove_file(local).await;
            return Err(e);
        }
    }
    Ok(written)
}

/// Convert a byte-quota violation surfaced as `io::Error` by a backend copy
/// loop back into a descriptive fatal `Error::Other`.
fn map_byte_limit_error(e: Error) -> Error {
    match &e {
        Error::Io(io_err) => {
            let msg = io_err.to_string();
            if msg.contains("transfer byte limit exceeded")
                || msg.contains("global transfer byte limit exceeded")
            {
                Error::Other(msg)
            } else {
                e
            }
        }
        _ => e,
    }
}

/// `--source-region` / `--target-position` direct region transfer (no atomic replace).
#[allow(clippy::too_many_arguments)]
async fn get_region(
    session: &Arc<crate::session::Session>,
    remote: &str,
    local: &Path,
    remote_size: Option<u64>,
    opts: &GetOpts,
    manager: &Arc<SessionManager>,
    cancel: &CancellationToken,
) -> Result<u64> {
    let (from, limit) = match opts.source_region {
        Some((from, to)) => {
            if to <= from {
                return Err(Error::Path(format!(
                    "invalid source region {from}-{to}: end must be greater than start"
                )));
            }
            if remote_size.is_some_and(|r| to > r) {
                return Err(Error::Path(format!(
                    "source region {from}-{to} exceeds remote size {remote_size:?}"
                )));
            }
            (from, Some(to - from))
        }
        None => (0, None),
    };
    let pos = opts.target_position.unwrap_or(0);
    let reader = session.fs.read_range(remote, from, limit).await?;
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(local)
        .await
        .map_err(Error::Io)?;
    file.seek(SeekFrom::Start(pos)).await.map_err(Error::Io)?;
    let ascii = if opts.ascii {
        AsciiMode::Download
    } else {
        AsciiMode::Binary
    };
    let written = transfer_file_mode(
        reader,
        &mut file,
        &transfer_label(&format!("get {}", local.display())),
        limit,
        &manager.session_rate_limiter(),
        &manager.progress(),
        cancel,
        &NoopHook,
        ascii,
    )
    .await
    .map_err(|e| map_cancel_error(e, cancel))?;
    file.flush().await.map_err(Error::Io)?;
    file.sync_all().await.map_err(Error::Io)?;
    if let Some(len) = limit {
        if ascii == AsciiMode::Binary && written != len {
            return Err(short_read("source region"));
        }
    }
    Ok(written)
}

/// `put` / `reput` following the SPEC §5.5 decision table.
pub async fn put(
    manager: &Arc<SessionManager>,
    local: &Path,
    opts: PutOpts,
) -> Result<TransferStats> {
    let start = Instant::now();
    let session = manager.current()?;
    manager.sync_rate_limiter();
    let cancel = manager.cancel_token().child_token();
    let _link = link_cancel(opts.cancel.clone(), cancel.clone());
    if cancel.is_cancelled() {
        return Err(Error::Aborted);
    }

    let local = if local.is_absolute() {
        local.to_path_buf()
    } else {
        let lcwd = session.lcwd.read().await.clone();
        lcwd.join(local)
    };
    let local = moftp_core::path::expand_tilde(&local.to_string_lossy());
    let local_len = tokio::fs::metadata(&local)
        .await
        .map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                Error::Path(format!("local file not found: {}", local.display()))
            } else {
                Error::Io(e)
            }
        })?
        .len();

    let remote_path = if let Some(out) = &opts.output {
        resolve_remote(&session, out).await
    } else if let Some(base) = &opts.base {
        moftp_core::path::join_remote(base, &basename(&local.to_string_lossy()))
    } else {
        resolve_remote(&session, &basename(&local.to_string_lossy())).await
    };

    let caps = session.fs.caps();
    let (verify, policy, settings) = {
        let shared = manager.settings();
        let s = settings_read(&shared);
        (
            s.bool("xfer:verify"),
            RetryPolicy::from_settings(&s),
            s.clone(),
        )
    };
    if opts.erase_target {
        match session.fs.remove(&remote_path).await {
            Ok(()) => {}
            Err(Error::Path(_)) | Err(Error::Remote(_)) => {}
            Err(e) => return Err(e),
        }
    }

    // B1.2: protect existing remote targets on full uploads (not resume/region).
    let protect = !opts.erase_target
        && !opts.continue_
        && opts.source_region.is_none()
        && opts.target_position.is_none();
    let plan = if protect {
        Some(
            OverwritePlan::prepare(
                RemoteTarget {
                    fs: Arc::clone(&session.fs),
                    path: remote_path.clone(),
                },
                &settings,
            )
            .await?,
        )
    } else {
        None
    };
    let remote_path = plan
        .as_ref()
        .map_or_else(|| remote_path.clone(), |p| p.target.path.clone());

    let limiter = manager.session_rate_limiter();
    let progress = manager.progress();
    let label = transfer_label(&format!("put {}", local.display()));
    let bytes = match with_retry(&policy, &cancel, |attempt| {
        let session = Arc::clone(&session);
        let cancel = cancel.clone();
        let limiter = limiter.clone();
        let progress = Arc::clone(&progress);
        let local = local.clone();
        let remote_path = remote_path.clone();
        let label = label.clone();
        let opts = opts.clone();
        let caps = caps.clone();
        async move {
            put_attempt(
                &session,
                &remote_path,
                &local,
                local_len,
                &label,
                &opts,
                &caps,
                verify,
                &limiter,
                &progress,
                &cancel,
                attempt,
            )
            .await
        }
    })
    .await
    {
        Ok(n) => n,
        Err(e) => {
            if let Some(plan) = plan {
                plan.on_failure().await;
            }
            return Err(map_cancel_error(e, &cancel));
        }
    };
    if let Some(plan) = plan {
        plan.on_success().await?;
    }

    if opts.remove_source {
        tokio::fs::remove_file(&local).await.map_err(Error::Io)?;
    }
    Ok(TransferStats {
        bytes,
        total: Some(local_len),
        elapsed: elapsed_since(start),
    })
}

#[allow(clippy::too_many_arguments)]
async fn put_attempt(
    session: &Arc<crate::session::Session>,
    remote: &str,
    local: &Path,
    local_len: u64,
    label: &str,
    opts: &PutOpts,
    caps: &moftp_core::Caps,
    verify: bool,
    limiter: &moftp_core::rate::RateLimiter,
    progress: &Arc<dyn ProgressSink>,
    cancel: &CancellationToken,
    attempt: usize,
) -> Result<u64> {
    if cancel.is_cancelled() {
        return Err(Error::Aborted);
    }
    let fs = &session.fs;
    let r = remote_size_or_none(fs, remote).await?.unwrap_or(0);
    let ascii = if opts.ascii {
        AsciiMode::Upload
    } else {
        AsciiMode::Binary
    };

    // Region / target-position mode writes at an explicit offset.
    if opts.source_region.is_some() || opts.target_position.is_some() {
        if ascii == AsciiMode::Upload {
            return Err(Error::Unsupported(
                "ASCII mode with --source-region/--target-position".into(),
            ));
        }
        let (from, limit) = match opts.source_region {
            Some((from, to)) => {
                if to <= from || to > local_len {
                    return Err(Error::Path(format!(
                        "invalid source region {from}-{to} for local size {local_len}"
                    )));
                }
                (from, Some(to - from))
            }
            None => (0, None),
        };
        let offset = opts.target_position.unwrap_or(0);
        if offset > 0 && !(caps.rest_upload || caps.append) {
            return Err(Error::Unsupported("resume not supported".into()));
        }
        let reader = fs_read_local(local, from, limit).await?;
        let reader = CancelReader::new(reader, cancel.clone());
        let read_len = limit.unwrap_or(local_len.saturating_sub(from));
        let written = fs
            .write_from(remote, offset, Box::pin(reader))
            .await
            .map_err(|e| map_byte_limit_error(map_cancel_error(e, cancel)))?;
        if ascii == AsciiMode::Binary && written != read_len {
            return Err(short_read("upload"));
        }
        check_remote_size(fs, remote, r.max(offset + read_len)).await?;
        return Ok(written);
    }

    // `-c` absent and remote exists: default overwrite (SPEC §5.5 last row).
    if !opts.continue_ && !opts.erase_target && r > 0 {
        return put_full(
            fs, remote, local, local_len, label, verify, limiter, progress, cancel, ascii,
        )
        .await;
    }

    if ascii == AsciiMode::Upload {
        return put_full(
            fs, remote, local, local_len, label, verify, limiter, progress, cancel, ascii,
        )
        .await;
    }

    if caps.rest_upload || caps.append {
        if r == local_len && r > 0 {
            tracing::info!("already uploaded: {remote} ({r} bytes)");
            return Ok(0);
        }
        if r > local_len {
            return Err(Error::Path(format!(
                "remote file is larger than local: {remote} (remote {r} > local {local_len})"
            )));
        }
        if 0 < r && r < local_len {
            if attempt > 0 {
                let _ = fs.reconnect().await;
            }
            let len = local_len - r;
            let reader = fs_read_local(local, r, Some(len)).await?;
            let reader = CancelReader::new(reader, cancel.clone());
            let written = fs
                .write_from(remote, r, Box::pin(reader))
                .await
                .map_err(|e| map_byte_limit_error(map_cancel_error(e, cancel)))?;
            if ascii == AsciiMode::Binary && written != len {
                return Err(short_read("upload"));
            }
            check_remote_size(fs, remote, local_len).await?;
            if verify && ascii == AsciiMode::Binary {
                verify_sha256(fs, remote, local).await?;
            }
            return Ok(written);
        }
        return put_full(
            fs, remote, local, local_len, label, verify, limiter, progress, cancel, ascii,
        )
        .await;
    }

    // Neither REST STOR nor APPE available.
    if opts.continue_ && r > 0 {
        return Err(Error::Unsupported("resume not supported".into()));
    }
    put_full(
        fs, remote, local, local_len, label, verify, limiter, progress, cancel, ascii,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn put_full(
    fs: &DynFs,
    remote: &str,
    local: &Path,
    local_len: u64,
    label: &str,
    verify: bool,
    limiter: &moftp_core::rate::RateLimiter,
    progress: &Arc<dyn ProgressSink>,
    cancel: &CancellationToken,
    ascii: AsciiMode,
) -> Result<u64> {
    // `write_from` runs the backend's own copy loop; wrap the reader to report
    // progress, rate-limit bytes, and honor cancellation promptly.
    let (reader, expected_len, ascii_temp) = if ascii == AsciiMode::Upload {
        let (mut temp, mut out) = TempFile::create(local).await?;
        let src = fs_read_local(local, 0, None).await?;
        let src = CancelReader::new(src, cancel.clone());
        let silent: Arc<dyn ProgressSink> = Arc::new(moftp_core::SilentProgress);
        let res = transfer_file_mode(
            Box::pin(src),
            &mut out,
            label,
            None,
            limiter,
            &silent,
            cancel,
            &NoopHook,
            ascii,
        )
        .await;
        if let Err(e) = res {
            temp.cleanup().await;
            return Err(map_cancel_error(e, cancel));
        }
        out.flush().await.map_err(Error::Io)?;
        let len = out.metadata().await.map_err(Error::Io)?.len();
        drop(out);
        let file = tokio::fs::File::open(temp.path())
            .await
            .map_err(Error::Io)?;
        (Box::pin(file) as moftp_core::BoxReader, len, Some(temp))
    } else {
        (fs_read_local(local, 0, None).await?, local_len, None)
    };
    let reader = CancelReader::new(reader, cancel.clone());
    let reader = moftp_core::rate::RateLimitedReader::new(reader, limiter.clone());
    let reader = ProgressReader::new(
        reader,
        label.to_string(),
        expected_len,
        Arc::clone(progress),
        cancel.clone(),
    );
    let written = fs
        .write_from(remote, 0, Box::pin(reader))
        .await
        .map_err(|e| map_byte_limit_error(map_cancel_error(e, cancel)))?;
    drop(ascii_temp);
    if ascii == AsciiMode::Binary && written != expected_len {
        return Err(short_read("upload"));
    }
    check_remote_size(fs, remote, expected_len).await?;
    if verify && ascii == AsciiMode::Binary {
        verify_sha256(fs, remote, local).await?;
    }
    Ok(written)
}

async fn fs_read_local(
    path: &Path,
    offset: u64,
    limit: Option<u64>,
) -> Result<moftp_core::BoxReader> {
    let mut file = tokio::fs::File::open(path).await.map_err(Error::Io)?;
    file.seek(SeekFrom::Start(offset))
        .await
        .map_err(Error::Io)?;
    Ok(match limit {
        Some(n) => Box::pin(file.take(n)),
        None => Box::pin(file),
    })
}

async fn remote_size_or_none(fs: &DynFs, path: &str) -> Result<Option<u64>> {
    if !fs.caps().size {
        return Ok(None);
    }
    match fs.size(path).await {
        Ok(n) => Ok(Some(n)),
        Err(Error::Path(msg)) if is_not_found(&msg) => Ok(None),
        Err(Error::Remote(msg)) if is_not_found(&msg) => Ok(None),
        Err(e) => Err(e),
    }
}

fn is_not_found(msg: &str) -> bool {
    let low = msg.to_ascii_lowercase();
    low.contains("no such file") || low.contains("not found") || low.contains("550")
}

async fn check_remote_size(fs: &DynFs, remote: &str, expected: u64) -> Result<()> {
    if !fs.caps().size {
        return Ok(());
    }
    let actual = fs.size(remote).await?;
    if actual != expected {
        return Err(Error::Remote(format!(
            "size mismatch after upload of {remote}: remote {actual} != expected {expected}"
        )));
    }
    Ok(())
}

/// Reports progress and enforces rate limits while the backend drives the copy
/// loop inside `write_from`.
struct ProgressReader<R> {
    inner: R,
    label: String,
    total: u64,
    done: u64,
    progress: Arc<dyn ProgressSink>,
    cancel: CancellationToken,
    started: bool,
    finished: bool,
}

impl<R> ProgressReader<R> {
    fn new(
        inner: R,
        label: String,
        total: u64,
        progress: Arc<dyn ProgressSink>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            inner,
            label,
            total,
            done: 0,
            progress,
            cancel,
            started: false,
            finished: false,
        }
    }
}

impl<R: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for ProgressReader<R> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        if self.cancel.is_cancelled() {
            return std::task::Poll::Ready(Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "transfer cancelled",
            )));
        }
        if !self.started {
            self.started = true;
            self.progress.start(&self.label, Some(self.total));
        }
        let before = buf.filled().len();
        let poll = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        if let std::task::Poll::Ready(Ok(())) = &poll {
            let n = buf.filled().len() - before;
            if n > 0 {
                self.done += n as u64;
                self.progress.update(&self.label, n as u64);
                if self.done >= self.total && !self.finished {
                    self.finished = true;
                    self.progress.finish(&self.label, true);
                }
            }
        }
        poll
    }
}

impl<R> Drop for ProgressReader<R> {
    fn drop(&mut self) {
        if self.started && !self.finished {
            self.progress.finish(&self.label, false);
        }
    }
}
