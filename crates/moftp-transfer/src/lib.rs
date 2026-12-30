//! Transfer layer for moftp: session management, single-file and batch
//! transfers, reliable retry and chunked `pget` (WBS T4 / T5), plus background
//! jobs, per-site queues and scheduling (WBS T7).

pub use tokio_util::sync::CancellationToken;

pub mod jobs;
pub mod ops;
pub mod queue;
pub mod scheduler;
pub mod session;

pub use jobs::{
    exit_policy, job_exec, ConnectionLimit, ExitPolicy, Job, JobExec, JobExecWithProgress, JobInfo,
    JobManager, JobState, ProgressHandle,
};
pub use ops::{BatchOpts, GetOpts, PgetOpts, PgetOutcome, PutOpts, TransferOps, TransferStats};
pub use queue::{QueueItemInfo, QueueManager};
pub use scheduler::{parse_time_spec, parse_time_spec_at, Scheduler};
pub use session::{FsFactory, Session, SessionManager};

use std::path::Path;
use std::sync::Arc;

use moftp_core::error::Result;

impl SessionManager {
    /// Returns a cloneable transfer facade bound to this manager.
    pub fn ops(self: &Arc<Self>) -> TransferOps {
        TransferOps::new(Arc::clone(self))
    }

    pub async fn get(self: &Arc<Self>, remote: &str, opts: GetOpts) -> Result<TransferStats> {
        ops::single::get(self, remote, opts).await
    }

    pub async fn put(self: &Arc<Self>, local: &Path, opts: PutOpts) -> Result<TransferStats> {
        ops::single::put(self, local, opts).await
    }

    pub async fn mget(
        self: &Arc<Self>,
        patterns: &[String],
        opts: BatchOpts,
    ) -> Result<TransferStats> {
        ops::batch::mget(self, patterns, opts).await
    }

    pub async fn mput(
        self: &Arc<Self>,
        patterns: &[String],
        opts: BatchOpts,
    ) -> Result<TransferStats> {
        ops::batch::mput(self, patterns, opts).await
    }

    pub async fn pget(self: &Arc<Self>, remote: &str, opts: PgetOpts) -> Result<TransferStats> {
        ops::pget::pget(self, remote, opts).await.map(|o| o.stats)
    }

    pub async fn pget_detailed(
        self: &Arc<Self>,
        remote: &str,
        opts: PgetOpts,
    ) -> Result<PgetOutcome> {
        ops::pget::pget(self, remote, opts).await
    }
}
