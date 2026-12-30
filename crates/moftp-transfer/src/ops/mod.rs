//! Transfer operations: single-file get/put, batch mget/mput, chunked pget.
//!
//! [`TransferOps`] is a cheap cloneable handle around [`Arc<SessionManager>`]
//! intended to be embedded by mirror / jobs / CLI.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use moftp_core::error::Result;
use tokio_util::sync::CancellationToken;

use crate::session::SessionManager;

pub mod batch;
pub mod common;
pub mod mirror;
pub mod pget;
pub mod single;

pub use common::{
    elapsed_since, finish_reader, hex_digest, link_cancel, local_exists, local_size,
    map_cancel_error, resolve_local_target, resolve_remote, settings_read, sha256_file,
    sha256_reader, short_read, sleep_or_cancel, temp_file_name, transfer_file, transfer_file_mode,
    transfer_file_with_hook, verify_sha256, with_retry, AsciiMode, CancelLink, CancelReader,
    NoopHook, RetryPolicy, TempFile, TransferHook, TransferStats,
};
pub use mirror::{
    apply_filters, build_plan, execute, is_excluded, parse_cutoff, parse_mirror_args,
    parse_size_range, resolve_sides, scan_side, Cutoff, DirNode, FilterKind, FilterMatch,
    FilterMatcher, FilterRule, MirrorOps, MirrorOpts, MirrorResult, OnChangeHandler, PlanDir,
    PlanSymlink, PlanTransfer, RecursionMode, ScanResult, ScanTree, Side, TransferPlan,
};
pub use pget::PgetOutcome;

/// Options for `get` / `get1` / `reget` (PLAN §2 + SPEC §5.4).
#[derive(Clone, Debug)]
pub struct GetOpts {
    /// `-o`: exact local destination file.
    pub output: Option<PathBuf>,
    /// `-O`: local destination directory.
    pub base: Option<PathBuf>,
    /// `-c`: resume from the current local size.
    pub continue_: bool,
    /// `-E`: delete the remote source after a verified download.
    pub remove_source: bool,
    /// `-e`: erase the local target before starting.
    pub erase_target: bool,
    /// `mirror --overwrite`: overwrite in place (temp-file + atomic commit)
    /// without erasing, resuming or rejecting a larger existing local target.
    pub overwrite_in_place: bool,
    /// `-a`: ASCII mode (CRLF -> LF).
    pub ascii: bool,
    /// `-P N`: file-level parallelism (used by batch helpers).
    pub parallel: usize,
    /// Download a chunk of the remote source only (`--source-region=from-to`).
    pub source_region: Option<(u64, u64)>,
    /// Write at this offset in the local target (`--target-position=pos`).
    pub target_position: Option<u64>,
    /// If `Some(n) > 1`, use pget with `n` independent connections.
    pub pget_n: Option<usize>,
    pub cancel: CancellationToken,
}

impl Default for GetOpts {
    fn default() -> Self {
        Self {
            output: None,
            base: None,
            continue_: false,
            remove_source: false,
            erase_target: false,
            overwrite_in_place: false,
            ascii: false,
            parallel: 1,
            source_region: None,
            target_position: None,
            pget_n: None,
            cancel: CancellationToken::new(),
        }
    }
}

/// Options for `put` / `reput` (SPEC §5.5).
#[derive(Clone, Debug)]
pub struct PutOpts {
    /// `-o`: exact remote destination path.
    pub output: Option<String>,
    /// `-O`: remote destination directory.
    pub base: Option<String>,
    /// `-c`: resume from the current remote size.
    pub continue_: bool,
    /// `-E`: delete the local source after a verified upload.
    pub remove_source: bool,
    /// `-e`: erase the remote target before starting.
    pub erase_target: bool,
    /// `-a`: ASCII mode (LF -> CRLF).
    pub ascii: bool,
    /// `-P N`: file-level parallelism (used by batch helpers).
    pub parallel: usize,
    /// Upload only `[from, to)` of the local source.
    pub source_region: Option<(u64, u64)>,
    /// Write at this offset in the remote target.
    pub target_position: Option<u64>,
    pub cancel: CancellationToken,
}

impl Default for PutOpts {
    fn default() -> Self {
        Self {
            output: None,
            base: None,
            continue_: false,
            remove_source: false,
            erase_target: false,
            ascii: false,
            parallel: 1,
            source_region: None,
            target_position: None,
            cancel: CancellationToken::new(),
        }
    }
}

/// Options shared by `mget` and `mput` (T5.1).
#[derive(Clone, Debug)]
pub struct BatchOpts {
    /// `-O`: local destination directory for `mget`.
    pub base: Option<PathBuf>,
    /// `-O`: remote destination directory for `mput`.
    pub remote_base: Option<String>,
    /// `-c`: continue partial transfers.
    pub continue_: bool,
    /// `-E`: remove source files after successful transfer.
    pub remove_source: bool,
    /// `-e`: erase targets before transfer.
    pub erase_target: bool,
    /// `-a`: ASCII mode.
    pub ascii: bool,
    /// `-d`: preserve relative directory structure.
    pub keep_dirs: bool,
    /// `-P N`: maximum concurrent file transfers.
    pub parallel: usize,
    pub cancel: CancellationToken,
}

impl Default for BatchOpts {
    fn default() -> Self {
        Self {
            base: None,
            remote_base: None,
            continue_: false,
            remove_source: false,
            erase_target: false,
            ascii: false,
            keep_dirs: false,
            parallel: 1,
            cancel: CancellationToken::new(),
        }
    }
}

/// Options for `pget` (T5.2 / T5.3, SPEC §5.6).
#[derive(Clone, Debug)]
pub struct PgetOpts {
    /// `-o`: exact local destination file.
    pub output: Option<PathBuf>,
    /// `-O`: local destination directory.
    pub base: Option<PathBuf>,
    /// `-c`: resume using `<local>.lftp-pget-status`.
    pub continue_: bool,
    /// `-E`: delete the remote source after a verified download.
    pub remove_source: bool,
    /// `-e`: erase the local target before starting.
    pub erase_target: bool,
    /// `-a`: ASCII mode (signals degradation to single connection).
    pub ascii: bool,
    /// `-n N`: number of chunks / independent connections.
    pub pget_n: Option<usize>,
    pub cancel: CancellationToken,
}

impl Default for PgetOpts {
    fn default() -> Self {
        Self {
            output: None,
            base: None,
            continue_: false,
            remove_source: false,
            erase_target: false,
            ascii: false,
            pget_n: None,
            cancel: CancellationToken::new(),
        }
    }
}

/// High-level transfer facade shared by future mirror / jobs / CLI code.
#[derive(Clone)]
pub struct TransferOps {
    manager: Arc<SessionManager>,
}

impl TransferOps {
    pub fn new(manager: Arc<SessionManager>) -> Self {
        Self { manager }
    }

    pub fn manager(&self) -> &Arc<SessionManager> {
        &self.manager
    }

    /// Cancel all transfers started through this manager.
    pub fn cancel_all(&self) {
        self.manager.cancel_all();
    }

    pub fn cancel_token(&self) -> CancellationToken {
        self.manager.cancel_token()
    }

    pub async fn get(&self, remote: &str, opts: GetOpts) -> Result<TransferStats> {
        single::get(&self.manager, remote, opts).await
    }

    pub async fn put(&self, local: &Path, opts: PutOpts) -> Result<TransferStats> {
        single::put(&self.manager, local, opts).await
    }

    pub async fn mget(&self, patterns: &[String], opts: BatchOpts) -> Result<TransferStats> {
        batch::mget(&self.manager, patterns, opts).await
    }

    pub async fn mput(&self, patterns: &[String], opts: BatchOpts) -> Result<TransferStats> {
        batch::mput(&self.manager, patterns, opts).await
    }

    pub async fn pget(&self, remote: &str, opts: PgetOpts) -> Result<TransferStats> {
        pget::pget(&self.manager, remote, opts)
            .await
            .map(|o| o.stats)
    }

    pub async fn pget_detailed(&self, remote: &str, opts: PgetOpts) -> Result<PgetOutcome> {
        pget::pget(&self.manager, remote, opts).await
    }

    /// Convenience entry point for mirror operations (WBS T6).
    pub fn mirror_ops(&self) -> MirrorOps {
        MirrorOps::new(Arc::clone(&self.manager))
    }
}
