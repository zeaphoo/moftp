use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

const BUF_SIZE: usize = 64 * 1024;

/// Shared token-bucket rate limiter (bytes/sec), used across all concurrent transfers.
/// All state is held in a `std::sync::Mutex` and never kept across an `.await`.
#[derive(Clone, Default)]
pub struct RateLimiter {
    inner: Arc<Mutex<Bucket>>,
}

struct Bucket {
    rate: f64,
    tokens: f64,
    last: Instant,
    burst: f64,
}

impl Default for Bucket {
    fn default() -> Self {
        Self {
            rate: 0.0,
            tokens: f64::INFINITY,
            last: Instant::now(),
            burst: f64::INFINITY,
        }
    }
}

impl Bucket {
    fn refill(&mut self, now: Instant) {
        if self.rate <= 0.0 {
            self.tokens = f64::INFINITY;
            self.last = now;
            return;
        }
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + elapsed * self.rate).min(self.burst);
    }

    /// Consume `bytes` tokens, or return the time to wait before retrying.
    fn take_or_wait(&mut self, bytes: usize, now: Instant) -> Option<Duration> {
        self.refill(now);
        let need = bytes as f64;
        if self.tokens >= need {
            self.tokens -= need;
            None
        } else if self.rate > 0.0 {
            Some(Duration::from_secs_f64((need - self.tokens) / self.rate))
        } else {
            None
        }
    }

    fn refund(&mut self, bytes: usize) {
        if self.rate > 0.0 && self.tokens.is_finite() {
            self.tokens = (self.tokens + bytes as f64).min(self.burst);
        }
    }
}

impl RateLimiter {
    pub fn new(rate_bps: u64) -> Self {
        let limiter = Self::default();
        limiter.set_rate(rate_bps);
        limiter
    }

    /// Update the rate immediately; in-flight transfers pick up the new value.
    pub fn set_rate(&self, rate_bps: u64) {
        let mut b = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        b.rate = rate_bps as f64;
        if b.rate > 0.0 {
            b.burst = b.rate.max(BUF_SIZE as f64);
            b.tokens = b.rate.min(BUF_SIZE as f64);
        } else {
            b.burst = f64::INFINITY;
            b.tokens = f64::INFINITY;
        }
        b.last = Instant::now();
    }

    pub fn rate(&self) -> u64 {
        let b = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if b.rate > 0.0 {
            b.rate as u64
        } else {
            0
        }
    }

    /// Wait until `bytes` tokens are available, consuming them.
    pub async fn acquire(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        loop {
            let wait = {
                let mut b = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                b.take_or_wait(bytes, Instant::now())
            };
            match wait {
                None => return,
                // Cap each sleep so hot `set_rate` changes take effect promptly.
                Some(d) => {
                    tokio::time::sleep(
                        d.clamp(Duration::from_millis(1), Duration::from_millis(200)),
                    )
                    .await
                }
            }
        }
    }

    fn refund(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let mut b = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        b.refund(bytes);
    }
}

/// AsyncRead wrapper enforcing a shared rate limit on reads.
pub struct RateLimitedReader<R> {
    inner: R,
    limiter: RateLimiter,
    pending: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
    reserved: usize,
}

impl<R> RateLimitedReader<R> {
    pub fn new(inner: R, limiter: RateLimiter) -> Self {
        Self {
            inner,
            limiter,
            pending: None,
            reserved: 0,
        }
    }

    pub fn into_inner(self) -> R {
        self.inner
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for RateLimitedReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let limit = buf.remaining().min(BUF_SIZE);
        if limit == 0 {
            return Poll::Ready(Ok(()));
        }
        if self.pending.is_none() {
            let limiter = self.limiter.clone();
            self.pending = Some(Box::pin(async move { limiter.acquire(limit).await }));
            self.reserved = limit;
        }
        if let Some(fut) = self.pending.as_mut() {
            if fut.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
        }
        self.pending = None;

        let sub = buf.initialize_unfilled_to(limit);
        let mut inner_buf = ReadBuf::new(sub);
        let poll = Pin::new(&mut self.inner).poll_read(cx, &mut inner_buf);
        match poll {
            Poll::Ready(Ok(())) => {
                let read = inner_buf.filled().len();
                buf.advance(read);
                self.limiter.refund(self.reserved.saturating_sub(read));
                self.reserved = 0;
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(e)) => {
                self.limiter.refund(self.reserved);
                self.reserved = 0;
                Poll::Ready(Err(e))
            }
            Poll::Pending => {
                // Tokens stay reserved; no refund until poll_read completes.
                Poll::Pending
            }
        }
    }
}

/// Copy all bytes from `reader` to `writer`, applying the shared rate limit and
/// calling `on_progress` with each chunk's byte count.
pub async fn copy_limited<R, W, F>(
    mut reader: R,
    mut writer: W,
    limiter: RateLimiter,
    mut on_progress: F,
) -> std::io::Result<u64>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    F: FnMut(u64),
{
    let mut total = 0u64;
    let mut buf = vec![0u8; BUF_SIZE];
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        limiter.acquire(n).await;
        writer.write_all(&buf[..n]).await?;
        total += n as u64;
        on_progress(n as u64);
    }
    writer.flush().await?;
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn bucket_accounting_is_deterministic() {
        let t0 = Instant::now();
        let mut b = Bucket {
            rate: 102_400.0,
            tokens: 0.0,
            last: t0,
            burst: 102_400.0,
        };
        // 1024 bytes at 100 KiB/s requires 10 ms.
        assert_eq!(b.take_or_wait(1024, t0), Some(Duration::from_millis(10)));
        assert_eq!(
            b.take_or_wait(1024, t0 + Duration::from_millis(5)),
            Some(Duration::from_millis(5))
        );
        assert_eq!(b.take_or_wait(1024, t0 + Duration::from_millis(10)), None);
        assert_eq!(
            b.take_or_wait(2048, t0 + Duration::from_millis(10)),
            Some(Duration::from_millis(20))
        );
        b.refund(1024);
        assert_eq!(b.take_or_wait(1024, t0 + Duration::from_millis(10)), None);
    }

    #[test]
    fn unlimited_when_rate_zero() {
        let t0 = Instant::now();
        let mut b = Bucket::default();
        assert_eq!(b.take_or_wait(10 * 1024 * 1024, t0), None);
    }

    #[tokio::test]
    async fn set_rate_hot_update() {
        let limiter = RateLimiter::default();
        assert_eq!(limiter.rate(), 0);
        limiter.acquire(1024 * 1024).await; // unlimited
        limiter.set_rate(100 * 1024);
        assert_eq!(limiter.rate(), 102400);
        // Initial burst is 64 KiB, so 100 KiB still needs ~36.6 KiB / 100 KiB/s.
        let start = Instant::now();
        limiter.acquire(100 * 1024).await;
        assert!(start.elapsed() >= Duration::from_millis(250));
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn copy_limited_enforces_rate_and_reports_progress() {
        let data = vec![0x5Au8; 128 * 1024];
        let limiter = RateLimiter::new(512 * 1024);
        let mut out = Vec::new();
        let mut reported = 0u64;
        let start = Instant::now();
        let written = copy_limited(Cursor::new(data.clone()), &mut out, limiter, |n| {
            reported += n
        })
        .await
        .unwrap();
        assert_eq!(written, data.len() as u64);
        assert_eq!(reported, data.len() as u64);
        assert_eq!(out, data);
        assert!(start.elapsed() >= Duration::from_millis(90));
    }

    #[tokio::test]
    async fn concurrent_copies_share_one_bucket() {
        let limiter = RateLimiter::new(320 * 1024);
        let mut handles = Vec::new();
        for _ in 0..10 {
            let lim = limiter.clone();
            handles.push(tokio::spawn(async move {
                let data = vec![7u8; 16 * 1024];
                let mut out = Vec::new();
                copy_limited(Cursor::new(data), &mut out, lim, |_| {})
                    .await
                    .unwrap();
                out.len() as u64
            }));
        }
        let start = Instant::now();
        let mut total = 0u64;
        for h in handles {
            total += h.await.unwrap();
        }
        assert_eq!(total, 10 * 16 * 1024);
        // 160 KiB with 64 KiB initial burst at 320 KiB/s takes at least ~0.3s.
        assert!(start.elapsed() >= Duration::from_millis(250));
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn rate_limited_reader_enforces_rate() {
        let data = vec![0xABu8; 128 * 1024];
        let mut reader =
            RateLimitedReader::new(Cursor::new(data.clone()), RateLimiter::new(512 * 1024));
        let mut out = Vec::new();
        let start = Instant::now();
        tokio::io::copy(&mut reader, &mut out).await.unwrap();
        assert_eq!(out, data);
        assert!(start.elapsed() >= Duration::from_millis(90));
    }
}
