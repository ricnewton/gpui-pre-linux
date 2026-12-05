//! Explicit artwork transport. Ordinary GPUI clipboard cache reads are not acknowledgements.
use super::platform::LinuxPlatform;
use futures::future::LocalBoxFuture;
use sha2::{Digest, Sha256};
use std::{
    cell::RefCell,
    fmt,
    rc::Weak,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

/// 36 MiB portable container encoded as base64, plus a bounded format prefix.
pub const MAX_VERIFIED_CLIPBOARD_BYTES: usize = 50_331_648 + 1024;
pub const MAX_VERIFIED_CLIPBOARD_TIME: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifiedClipboardError {
    Busy,
    Unavailable,
    MissingFocus,
    MissingSerial,
    Cancelled,
    Replaced,
    Deadline,
    TooLarge,
    InvalidText,
    Transfer(String),
}
impl fmt::Display for VerifiedClipboardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for VerifiedClipboardError {}
pub(crate) type Result<T> = std::result::Result<T, VerifiedClipboardError>;
pub(crate) type TransferFuture = LocalBoxFuture<'static, Result<Vec<u8>>>;

/// This proves a completed transport, not permission to delete artwork.
#[derive(Debug, Clone)]
pub struct ClipboardPublication {
    pub token: String,
    pub byte_length: usize,
    /// SHA-256 of the exact transported envelope, not the decoded fragment.
    pub transport_sha256: String,
}

#[derive(Clone)]
pub struct VerifiedClipboardHandle {
    pub(crate) platform: Weak<LinuxPlatform>,
}
impl VerifiedClipboardHandle {
    pub fn publish(
        &self,
        text: String,
        timeout: Duration,
    ) -> LocalBoxFuture<'static, Result<ClipboardPublication>> {
        let Some(platform) = self.platform.upgrade() else {
            return Box::pin(async { Err(VerifiedClipboardError::Unavailable) });
        };
        let transfer = match platform.begin_verified_clipboard(text.len(), timeout) {
            Ok(transfer) => transfer,
            Err(error) => return Box::pin(async move { Err(error) }),
        };
        let lease = TransferLease(transfer.clone());
        Box::pin(async move {
            let _lease = lease;
            transfer.check()?;
            let expected: Arc<[u8]> = Arc::from(text.into_bytes());
            let result = platform
                .publish_verified_clipboard(expected.clone(), transfer.clone())
                .await;
            let result = match result {
                Err(error) => Err(error),
                Ok(actual) => {
                    let verification = transfer.clone();
                    worker(move || {
                        verification.check()?;
                        if actual.len() != expected.len() {
                            return Err(VerifiedClipboardError::Replaced);
                        }
                        let mut digest = Sha256::new();
                        for (actual, expected) in
                            actual.chunks(256 * 1024).zip(expected.chunks(256 * 1024))
                        {
                            verification.check()?;
                            if actual != expected {
                                return Err(VerifiedClipboardError::Replaced);
                            }
                            digest.update(actual);
                        }
                        verification.check()?;
                        Ok(ClipboardPublication {
                            token: verification.token.clone(),
                            byte_length: actual.len(),
                            transport_sha256: format!("{:x}", digest.finalize()),
                        })
                    })
                    .await
                }
            };
            // Recheck on the calling event loop after background work returns;
            // ordinary Copy may have cancelled authority while it completed.
            let result = result.and_then(|value| {
                transfer.check()?;
                Ok(value)
            });
            transfer.finish();
            result
        })
    }
    pub fn read_current(
        &self,
        max_bytes: usize,
        timeout: Duration,
    ) -> LocalBoxFuture<'static, Result<Vec<u8>>> {
        let Some(platform) = self.platform.upgrade() else {
            return Box::pin(async { Err(VerifiedClipboardError::Unavailable) });
        };
        let transfer = match platform.begin_verified_clipboard(max_bytes, timeout) {
            Ok(transfer) => transfer,
            Err(error) => return Box::pin(async move { Err(error) }),
        };
        let lease = TransferLease(transfer.clone());
        Box::pin(async move {
            let _lease = lease;
            transfer.check()?;
            let result = platform
                .read_verified_clipboard(transfer.clone())
                .await
                .and_then(|bytes| {
                    transfer.check()?;
                    Ok(bytes)
                });
            // Recheck on the calling event loop after background work returns;
            // ordinary Copy may have cancelled authority while it completed.
            let result = result.and_then(|value| {
                transfer.check()?;
                Ok(value)
            });
            transfer.finish();
            result
        })
    }
    /// Local publication authority only; external replacement remains an OS
    /// race. Call immediately before a guarded Cut commit on the event loop.
    pub fn is_current(&self, publication: &ClipboardPublication) -> bool {
        self.platform
            .upgrade()
            .is_some_and(|platform| platform.verified_clipboard_is_current(&publication.token))
    }
    /// Retires acknowledgement authority; never clears another owner's OS clipboard.
    pub fn cancel(&self) {
        if let Some(platform) = self.platform.upgrade() {
            platform.cancel_verified_clipboard();
        }
    }
}

#[derive(Default)]
pub(crate) struct VerificationState(RefCell<Option<Arc<Transfer>>>);
impl VerificationState {
    pub fn begin(&self, max_bytes: usize, timeout: Duration) -> Result<Arc<Transfer>> {
        if max_bytes > MAX_VERIFIED_CLIPBOARD_BYTES {
            return Err(VerifiedClipboardError::TooLarge);
        }
        if timeout.is_zero() || timeout > MAX_VERIFIED_CLIPBOARD_TIME {
            return Err(VerifiedClipboardError::Deadline);
        }
        let mut active = self.0.borrow_mut();
        if active.as_ref().is_some_and(|active| {
            !active.finished.load(Ordering::Acquire) && Instant::now() < active.deadline
        }) {
            return Err(VerifiedClipboardError::Busy);
        }
        if let Some(old) = active.take() {
            old.cancel();
        }
        let transfer = Arc::new(Transfer {
            token: uuid::Uuid::new_v4().to_string(),
            deadline: Instant::now() + timeout,
            max_bytes,
            cancelled: AtomicBool::new(false),
            finished: AtomicBool::new(false),
        });
        *active = Some(transfer.clone());
        Ok(transfer)
    }
    pub fn is_current(&self, token: &str) -> bool {
        self.0
            .borrow()
            .as_ref()
            .is_some_and(|transfer| transfer.token == token && transfer.check().is_ok())
    }
    pub fn cancel(&self) {
        if let Some(active) = self.0.borrow().as_ref() {
            active.cancel();
            active.finish();
        }
    }
}

// Dropping an unfinished caller retires its acknowledgement and stops bounded workers.
struct TransferLease(Arc<Transfer>);
impl Drop for TransferLease {
    fn drop(&mut self) {
        if !self.0.finished.load(Ordering::Acquire) {
            self.0.cancel();
        }
        self.0.finish();
    }
}

pub(crate) struct Transfer {
    pub token: String,
    pub deadline: Instant,
    pub max_bytes: usize,
    cancelled: AtomicBool,
    finished: AtomicBool,
}
impl Transfer {
    pub fn check(&self) -> Result<()> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(VerifiedClipboardError::Cancelled);
        }
        if Instant::now() >= self.deadline {
            return Err(VerifiedClipboardError::Deadline);
        }
        Ok(())
    }
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }
    pub fn finish(&self) {
        self.finished.store(true, Ordering::Release);
    }
    pub fn append(&self, buffer: &mut Vec<u8>, chunk: &[u8]) -> Result<()> {
        self.check()?;
        if chunk.len() > self.max_bytes.saturating_sub(buffer.len()) {
            return Err(VerifiedClipboardError::TooLarge);
        }
        buffer.extend_from_slice(chunk);
        Ok(())
    }
}

pub(crate) fn transfer_error(error: impl fmt::Display) -> VerifiedClipboardError {
    VerifiedClipboardError::Transfer(error.to_string())
}
pub(crate) fn failed(error: VerifiedClipboardError) -> TransferFuture {
    Box::pin(async move { Err(error) })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn simultaneous_transfer_workers_have_a_hard_capacity_and_release_it() {
        let mut release = Vec::new();
        let mut futures = Vec::new();
        for _ in 0..4 {
            let (send, receive) = std::sync::mpsc::channel();
            release.push(send);
            futures.push(worker(move || {
                receive.recv_timeout(Duration::from_secs(2)).unwrap();
                Ok(())
            }));
        }
        assert_eq!(
            smol::block_on(worker(|| Ok(()))),
            Err(VerifiedClipboardError::Busy)
        );
        for send in release {
            send.send(()).unwrap();
        }
        for future in futures {
            smol::block_on(future).unwrap();
        }
        let end = Instant::now() + Duration::from_secs(1);
        while active_worker_count() != 0 && Instant::now() < end {
            std::thread::yield_now();
        }
        assert_eq!(active_worker_count(), 0);
        smol::block_on(worker(|| Ok(()))).unwrap();
    }

    #[test]
    fn dropped_lease_cancels_worker_and_allows_new_independent_token() {
        let state = VerificationState::default();
        let old = state.begin(8, Duration::from_secs(1)).unwrap();
        {
            let _lease = TransferLease(old.clone());
        }
        assert_eq!(old.check(), Err(VerifiedClipboardError::Cancelled));
        let next = state.begin(8, Duration::from_secs(1)).unwrap();
        assert_ne!(old.token, next.token);
        assert!(next.check().is_ok());
        assert!(matches!(
            state.begin(MAX_VERIFIED_CLIPBOARD_BYTES + 1, Duration::from_secs(1)),
            Err(VerifiedClipboardError::TooLarge)
        ));
    }

    #[test]
    fn immutable_token_busy_cancel_limit_and_absolute_deadline() {
        let state = VerificationState::default();
        let a = state.begin(3, Duration::from_secs(1)).unwrap();
        assert!(matches!(
            state.begin(3, Duration::from_secs(1)),
            Err(VerifiedClipboardError::Busy)
        ));
        let mut bytes = vec![];
        a.append(&mut bytes, b"abc").unwrap();
        assert_eq!(
            a.append(&mut bytes, b"d"),
            Err(VerifiedClipboardError::TooLarge)
        );
        assert_eq!(bytes, b"abc");
        state.cancel();
        assert_eq!(a.check(), Err(VerifiedClipboardError::Cancelled));
        a.finish();
        let b = state.begin(3, Duration::from_millis(1)).unwrap();
        assert_ne!(a.token, b.token);
        std::thread::sleep(Duration::from_millis(3));
        assert_eq!(b.check(), Err(VerifiedClipboardError::Deadline));
    }
}

static ACTIVE_WORKERS: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
pub(crate) fn active_worker_count() -> usize {
    ACTIVE_WORKERS.load(Ordering::Acquire)
}
struct WorkerPermit;
impl Drop for WorkerPermit {
    fn drop(&mut self) {
        ACTIVE_WORKERS.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) fn worker<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> LocalBoxFuture<'static, Result<T>> {
    if ACTIVE_WORKERS
        .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
            (count < 4).then_some(count + 1)
        })
        .is_err()
    {
        return Box::pin(async { Err(VerifiedClipboardError::Busy) });
    }
    let permit = WorkerPermit;
    let (send, receive) = futures::channel::oneshot::channel();
    let started = std::thread::Builder::new()
        .name("Clipboard transfer".into())
        .spawn(move || {
            let _permit = permit;
            let _ = send.send(work());
        });
    Box::pin(async move {
        started.map_err(transfer_error)?;
        receive.await.map_err(transfer_error)?
    })
}
