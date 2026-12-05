use std::{
    collections::HashMap,
    fs::File,
    io::{ErrorKind, Write},
    os::fd::{AsRawFd, BorrowedFd, OwnedFd},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use calloop::{LoopHandle, PostAction};
use filedescriptor::Pipe;
use strum::IntoEnumIterator;
use wayland_client::{Connection, protocol::wl_data_offer::WlDataOffer};
use wayland_protocols::wp::primary_selection::zv1::client::zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1;

use crate::linux::platform::{PIPE_READ_TIMEOUT, read_fd_with_timeout};
use gpui::{ClipboardEntry, ClipboardItem, Image, ImageFormat, hash};

/// Text mime types that we'll offer to other programs.
pub(crate) const TEXT_MIME_TYPES: [&str; 3] =
    ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];
pub(crate) const FILE_LIST_MIME_TYPE: &str = "text/uri-list";

/// Text mime types that we'll accept from other programs.
pub(crate) const ALLOWED_TEXT_MIME_TYPES: [&str; 2] = ["text/plain;charset=utf-8", "UTF8_STRING"];

pub(crate) struct Clipboard {
    connection: Connection,
    loop_handle: LoopHandle<'static, ()>,
    self_mime: String,

    // Internal clipboard
    contents: Option<ClipboardItem>,
    primary_contents: Option<ClipboardItem>,

    // External clipboard
    cached_read: Option<ClipboardItem>,
    current_offer: Option<Rc<SelectionOffer>>,
    selection_generation: u64,
    verified_sources: HashMap<String, VerifiedSource>,
    verified_authority: VerifiedAuthority,
    pending_verified: Option<PendingVerified>,
    cached_primary_read: Option<ClipboardItem>,
    current_primary_offer: Option<DataOffer<ZwpPrimarySelectionOfferV1>>,
}

// Move, rather than clone, the selected offer out of the transient DnD pool.
// Otherwise its two-entry eviction policy can destroy the active selection.
pub(crate) fn take_selection_offer<T>(
    pending: &mut Vec<T>,
    matches: impl Fn(&T) -> bool,
) -> Option<T> {
    let index = pending.iter().position(matches)?;
    Some(pending.remove(index))
}

pub(crate) trait ReceiveData {
    fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>);
}

impl ReceiveData for WlDataOffer {
    fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>) {
        self.receive(mime_type, fd);
    }
}

impl ReceiveData for ZwpPrimarySelectionOfferV1 {
    fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>) {
        self.receive(mime_type, fd);
    }
}

#[derive(Clone, Debug)]
/// Wrapper for `WlDataOffer` and `ZwpPrimarySelectionOfferV1`, used to help track mime types.
pub(crate) struct DataOffer<T: ReceiveData> {
    pub inner: T,
    mime_types: Vec<String>,
}

impl<T: ReceiveData> DataOffer<T> {
    pub fn new(offer: T) -> Self {
        Self {
            inner: offer,
            mime_types: Vec::new(),
        }
    }

    pub fn add_mime_type(&mut self, mime_type: String) {
        self.mime_types.push(mime_type)
    }

    fn has_mime_type(&self, mime_type: &str) -> bool {
        self.mime_types.iter().any(|t| t == mime_type)
    }

    fn read_bytes(&self, connection: &Connection, mime_type: &str) -> Option<Vec<u8>> {
        let pipe = Pipe::new().unwrap();
        self.inner.receive_data(mime_type.to_string(), unsafe {
            BorrowedFd::borrow_raw(pipe.write.as_raw_fd())
        });
        let fd = pipe.read;
        drop(pipe.write);

        connection.flush().unwrap();

        match read_fd_with_timeout(fd, PIPE_READ_TIMEOUT) {
            Ok(bytes) => Some(bytes),
            Err(err) => {
                log::error!("error reading clipboard pipe: {err:?}");
                None
            }
        }
    }

    fn read_text(&self, connection: &Connection) -> Option<ClipboardItem> {
        let mime_type = self.mime_types.iter().find(|&mime_type| {
            ALLOWED_TEXT_MIME_TYPES
                .iter()
                .any(|&allowed| allowed == mime_type)
        })?;
        let bytes = self.read_bytes(connection, mime_type)?;
        let text_content = match String::from_utf8(bytes) {
            Ok(content) => content,
            Err(e) => {
                log::error!("Failed to convert clipboard content to UTF-8: {}", e);
                return None;
            }
        };

        // Normalize the text to unix line endings, otherwise
        // copying from eg: firefox inserts a lot of blank
        // lines, and that is super annoying.
        let result = text_content.replace("\r\n", "\n");
        Some(ClipboardItem::new_string(result))
    }

    fn read_image(&self, connection: &Connection) -> Option<ClipboardItem> {
        for format in ImageFormat::iter() {
            let mime_type = format.mime_type();
            if !self.has_mime_type(mime_type) {
                continue;
            }

            if let Some(bytes) = self.read_bytes(connection, mime_type) {
                let id = hash(&bytes);
                return Some(ClipboardItem {
                    entries: vec![ClipboardEntry::Image(Image { format, bytes, id })],
                });
            }
        }
        None
    }
}

impl Clipboard {
    pub fn new(connection: Connection, loop_handle: LoopHandle<'static, ()>) -> Self {
        Self {
            connection,
            loop_handle,
            self_mime: format!("pid/{}", std::process::id()),

            contents: None,
            primary_contents: None,

            cached_read: None,
            current_offer: None,
            selection_generation: 0,
            verified_authority: VerifiedAuthority::default(),
            verified_sources: HashMap::new(),
            pending_verified: None,
            cached_primary_read: None,
            current_primary_offer: None,
        }
    }

    pub fn set(&mut self, item: ClipboardItem) {
        self.contents = Some(item);
    }

    pub fn set_primary(&mut self, item: ClipboardItem) {
        self.primary_contents = Some(item);
    }

    pub fn set_offer(&mut self, data_offer: Option<DataOffer<WlDataOffer>>) {
        self.verified_authority.invalidate();
        self.cached_read = None;
        self.selection_generation = self.selection_generation.saturating_add(1);
        self.current_offer = data_offer.map(|offer| Rc::new(SelectionOffer(offer)));
        if let Some(pending) = self.pending_verified.take() {
            let result = pending.transfer.check().and_then(|()| {
                if self
                    .current_offer
                    .as_ref()
                    .is_some_and(|offer| offer.has_mime_type(&pending.marker))
                {
                    Ok(())
                } else {
                    Err(crate::linux::verified_clipboard::VerifiedClipboardError::Replaced)
                }
            });
            if result.is_ok() {
                self.verified_authority.bind(pending.transfer.clone());
            }
            let _ = pending.ready.send(result);
        }
    }

    pub fn set_primary_offer(&mut self, data_offer: Option<DataOffer<ZwpPrimarySelectionOfferV1>>) {
        self.cached_primary_read = None;
        self.current_primary_offer = data_offer;
    }

    pub fn self_mime(&self) -> String {
        self.self_mime.clone()
    }

    pub fn send(&self, _mime_type: String, fd: OwnedFd) {
        if let Some(text) = self.contents.as_ref().and_then(|contents| contents.text()) {
            self.send_bytes(fd, text.as_bytes().to_owned());
        }
    }

    pub fn send_primary(&self, _mime_type: String, fd: OwnedFd) {
        if let Some(text) = self
            .primary_contents
            .as_ref()
            .and_then(|contents| contents.text())
        {
            self.send_bytes(fd, text.as_bytes().to_owned());
        }
    }

    pub fn read(&mut self) -> Option<ClipboardItem> {
        let offer = self.current_offer.as_ref()?;
        // Ordinary InputState self-paste must resolve the immutable source bytes,
        // never synchronously pipe-read our own source or return an older cache.
        if let Some(bytes) = self
            .verified_sources
            .iter()
            .find_map(|(marker, bytes)| offer.has_mime_type(marker).then_some(bytes))
        {
            return String::from_utf8(bytes.bytes.to_vec())
                .ok()
                .map(ClipboardItem::new_string);
        }
        if let Some(cached) = self.cached_read.clone() {
            return Some(cached);
        }

        if offer.has_mime_type(&self.self_mime) {
            return self.contents.clone();
        }

        let item = offer
            .read_text(&self.connection)
            .or_else(|| offer.read_image(&self.connection))?;

        self.cached_read = Some(item.clone());
        Some(item)
    }

    pub fn read_primary(&mut self) -> Option<ClipboardItem> {
        let offer = self.current_primary_offer.as_ref()?;
        if let Some(cached) = self.cached_primary_read.clone() {
            return Some(cached);
        }

        if offer.has_mime_type(&self.self_mime) {
            return self.primary_contents.clone();
        }

        let item = offer
            .read_text(&self.connection)
            .or_else(|| offer.read_image(&self.connection))?;

        self.cached_primary_read = Some(item.clone());
        Some(item)
    }

    pub fn send_bytes(&self, fd: OwnedFd, bytes: Vec<u8>) {
        let mut written = 0;
        self.loop_handle
            .insert_source(
                calloop::generic::Generic::new(
                    File::from(fd),
                    calloop::Interest::WRITE,
                    calloop::Mode::Level,
                ),
                move |_, file, _| {
                    let file = unsafe { file.get_mut() };
                    loop {
                        match file.write(&bytes[written..]) {
                            Ok(n) if written + n == bytes.len() => {
                                written += n;
                                break Ok(PostAction::Remove);
                            }
                            Ok(n) => written += n,
                            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                                break Ok(PostAction::Continue);
                            }
                            Err(_) => break Ok(PostAction::Remove),
                        }
                    }
                },
            )
            .unwrap();
    }
}

struct SelectionOffer(DataOffer<WlDataOffer>);
impl std::ops::Deref for SelectionOffer {
    type Target = DataOffer<WlDataOffer>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl Drop for SelectionOffer {
    fn drop(&mut self) {
        self.0.inner.destroy();
    }
}
// A dispatched replacement/focus event revokes this transfer even while its
// final digest worker is running. Keep it after ACK for is_current as well.
#[derive(Default)]
struct VerifiedAuthority(Option<Arc<crate::linux::verified_clipboard::Transfer>>);
impl VerifiedAuthority {
    fn bind(&mut self, transfer: Arc<crate::linux::verified_clipboard::Transfer>) {
        if self
            .0
            .as_ref()
            .is_some_and(|old| old.token != transfer.token)
        {
            self.invalidate();
        }
        self.0 = Some(transfer);
    }
    fn invalidate(&mut self) {
        if let Some(transfer) = self.0.take() {
            transfer.cancel();
        }
    }
    fn invalidate_token(&mut self, token: &str) {
        if self
            .0
            .as_ref()
            .is_some_and(|transfer| transfer.token == token)
        {
            self.invalidate();
        }
    }
}
impl Drop for VerifiedAuthority {
    fn drop(&mut self) {
        self.invalidate();
    }
}
struct VerifiedSource {
    bytes: Arc<[u8]>,
    cancelled: Arc<AtomicBool>,
}
impl Drop for VerifiedSource {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}
static ACTIVE_VERIFIED_SENDS: AtomicUsize = AtomicUsize::new(0);
struct VerifiedSendPermit;
impl Drop for VerifiedSendPermit {
    fn drop(&mut self) {
        ACTIVE_VERIFIED_SENDS.fetch_sub(1, Ordering::AcqRel);
    }
}
fn start_verified_send(
    fd: OwnedFd,
    bytes: Arc<[u8]>,
    cancelled: Arc<AtomicBool>,
) -> std::io::Result<()> {
    ACTIVE_VERIFIED_SENDS
        .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
            (n < 4).then_some(n + 1)
        })
        .map_err(|_| std::io::Error::other("verified clipboard sender capacity"))?;
    let permit = VerifiedSendPermit;
    // A fresh serving deadline: retained ownership must outlive the ACK deadline.
    let deadline = Instant::now() + crate::linux::verified_clipboard::MAX_VERIFIED_CLIPBOARD_TIME;
    std::thread::Builder::new()
        .name("Clipboard send".into())
        .spawn(move || {
            let _permit = permit;
            let _ = write_verified_pipe(fd, bytes, cancelled, deadline);
        })?;
    Ok(())
}
fn write_verified_pipe(
    fd: OwnedFd,
    bytes: Arc<[u8]>,
    cancelled: Arc<AtomicBool>,
    deadline: Instant,
) -> std::io::Result<()> {
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    if flags < 0
        || unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
    {
        return Err(std::io::Error::last_os_error());
    }
    let mut file = File::from(fd);
    let mut offset = 0;
    while offset < bytes.len() {
        if cancelled.load(Ordering::Acquire) {
            return Err(std::io::Error::new(
                ErrorKind::Interrupted,
                "clipboard source retired",
            ));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(std::io::Error::new(
                ErrorKind::TimedOut,
                "clipboard send deadline",
            ));
        }
        let mut poll = [filedescriptor::pollfd {
            fd: file.as_raw_fd(),
            events: filedescriptor::POLLOUT,
            revents: 0,
        }];
        filedescriptor::poll(&mut poll, Some(remaining.min(Duration::from_millis(25))))
            .map_err(std::io::Error::other)?;
        match file.write(&bytes[offset..bytes.len().min(offset + 64 * 1024)]) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    ErrorKind::WriteZero,
                    "clipboard send closed",
                ));
            }
            Ok(n) => offset += n,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
struct PendingVerified {
    marker: String,
    transfer: Arc<crate::linux::verified_clipboard::Transfer>,
    ready: futures::channel::oneshot::Sender<crate::linux::verified_clipboard::Result<()>>,
}
impl Clipboard {
    pub(crate) fn stage_verified(
        &mut self,
        bytes: Arc<[u8]>,
        transfer: Arc<crate::linux::verified_clipboard::Transfer>,
    ) -> crate::linux::verified_clipboard::Result<(
        String,
        futures::channel::oneshot::Receiver<crate::linux::verified_clipboard::Result<()>>,
    )> {
        // Retain the previous source until the compositor cancels it, but never
        // let delayed cancellation grow an unbounded collection of payloads.
        if self.verified_sources.len() >= 2 {
            return Err(crate::linux::verified_clipboard::VerifiedClipboardError::Busy);
        }
        let marker = format!("application/x-lasercraft-publication-{}", transfer.token);
        let (ready, receive) = futures::channel::oneshot::channel();
        self.verified_sources.insert(
            marker.clone(),
            VerifiedSource {
                bytes,
                cancelled: Arc::new(AtomicBool::new(false)),
            },
        );
        self.pending_verified = Some(PendingVerified {
            marker: marker.clone(),
            transfer,
            ready,
        });
        Ok((marker, receive))
    }
    pub(crate) fn retire_pending_verification(&mut self, token: &str) -> bool {
        let marker = format!("application/x-lasercraft-publication-{token}");
        if self
            .pending_verified
            .as_ref()
            .is_some_and(|pending| pending.marker == marker)
        {
            self.pending_verified.take();
        }
        let selected = self
            .current_offer
            .as_ref()
            .is_some_and(|offer| offer.has_mime_type(&marker));
        if !selected {
            self.verified_sources.remove(&marker);
        }
        selected
    }
    pub(crate) fn cancel_verified_source(&mut self, token: &str) {
        self.verified_authority.invalidate_token(token);
        let marker = format!("application/x-lasercraft-publication-{token}");
        self.verified_sources.remove(&marker);
        self.cached_read = None;
        if self
            .pending_verified
            .as_ref()
            .is_some_and(|pending| pending.marker == marker)
        {
            let pending = self.pending_verified.take().unwrap();
            let _ = pending.ready.send(Err(
                crate::linux::verified_clipboard::VerifiedClipboardError::Replaced,
            ));
        }
    }
    pub(crate) fn send_verified(&self, token: &str, mime: &str, fd: OwnedFd) {
        let marker = format!("application/x-lasercraft-publication-{token}");
        if let Some(bytes) = self.verified_sources.get(&marker) {
            if TEXT_MIME_TYPES.contains(&mime) || mime == marker {
                let _ = start_verified_send(fd, bytes.bytes.clone(), bytes.cancelled.clone());
            }
        }
    }
    pub(crate) fn verified_focus_lost(&mut self) {
        self.verified_authority.invalidate();
        if let Some(pending) = self.pending_verified.take() {
            pending.transfer.cancel();
            let _ = pending.ready.send(Err(
                crate::linux::verified_clipboard::VerifiedClipboardError::MissingFocus,
            ));
        }
    }
    pub(crate) fn verified_generation(&self) -> u64 {
        self.selection_generation
    }
    pub(crate) fn flush_verified(&self) -> crate::linux::verified_clipboard::Result<()> {
        self.connection
            .flush()
            .map_err(crate::linux::verified_clipboard::transfer_error)
    }

    pub(crate) fn read_verified(
        &mut self,
        transfer: Arc<crate::linux::verified_clipboard::Transfer>,
    ) -> crate::linux::verified_clipboard::TransferFuture {
        use crate::linux::verified_clipboard::{
            VerifiedClipboardError as E, failed, transfer_error, worker,
        };
        if let Err(error) = transfer.check() {
            return failed(error);
        }
        if self.selection_generation == u64::MAX {
            return failed(E::Unavailable);
        }
        let Some(offer) = self.current_offer.clone() else {
            return failed(E::Unavailable);
        };
        let Some(mime) = offer
            .mime_types
            .iter()
            .find(|mime| ALLOWED_TEXT_MIME_TYPES.contains(&mime.as_str()))
            .cloned()
        else {
            return failed(E::InvalidText);
        };
        self.verified_authority.bind(transfer.clone());
        let pipe = match Pipe::new() {
            Ok(pipe) => pipe,
            Err(error) => return failed(transfer_error(error)),
        };
        offer.inner.receive(mime, unsafe {
            BorrowedFd::borrow_raw(pipe.write.as_raw_fd())
        });
        drop(pipe.write);
        if let Err(error) = self.connection.flush() {
            return failed(transfer_error(error));
        }
        let read = worker(move || read_verified_pipe(pipe.read, transfer));
        Box::pin(async move {
            let result = read.await;
            drop(offer);
            result
        })
    }
}

fn read_verified_pipe(
    mut fd: filedescriptor::FileDescriptor,
    transfer: Arc<crate::linux::verified_clipboard::Transfer>,
) -> crate::linux::verified_clipboard::Result<Vec<u8>> {
    use crate::linux::verified_clipboard::{VerifiedClipboardError as E, transfer_error};
    use std::io::Read;
    fd.set_non_blocking(true).map_err(transfer_error)?;
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        transfer.check()?;
        let mut poll = [filedescriptor::pollfd {
            fd: fd.as_raw_fd(),
            events: filedescriptor::POLLIN,
            revents: 0,
        }];
        filedescriptor::poll(
            &mut poll,
            Some(
                transfer
                    .deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .min(std::time::Duration::from_millis(25)),
            ),
        )
        .map_err(transfer_error)?;
        match fd.read(&mut chunk) {
            Ok(0) => {
                std::str::from_utf8(&bytes).map_err(|_| E::InvalidText)?;
                return Ok(bytes);
            }
            Ok(n) => transfer.append(&mut bytes, &chunk[..n])?,
            Err(error)
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
            Err(error) => return Err(transfer_error(error)),
        }
    }
}

#[cfg(test)]
mod verified_offer_tests {
    use super::*;
    fn blocking_pipe() -> (OwnedFd, OwnedFd) {
        use std::os::fd::FromRawFd;
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
    }
    #[test]
    fn verified_sender_bounds_blocking_stalled_trickle_abandoned_and_capacity() {
        use std::io::Read;
        let bytes: Arc<[u8]> = vec![b'x'; 1024 * 1024].into();
        // The incoming descriptor is deliberately blocking, like a foreign client pipe.
        let (_read, write) = blocking_pipe();
        let start = Instant::now();
        assert_eq!(
            write_verified_pipe(
                write,
                bytes.clone(),
                Arc::new(AtomicBool::new(false)),
                start + Duration::from_millis(60)
            )
            .unwrap_err()
            .kind(),
            ErrorKind::TimedOut
        );
        assert!(start.elapsed() < Duration::from_secs(1));
        let (read, write) = blocking_pipe();
        let reader = std::thread::spawn(move || {
            let mut read = File::from(read);
            let mut chunk = [0; 512];
            while read.read(&mut chunk).unwrap_or(0) > 0 {
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let start = Instant::now();
        assert_eq!(
            write_verified_pipe(
                write,
                bytes.clone(),
                Arc::new(AtomicBool::new(false)),
                start + Duration::from_millis(60)
            )
            .unwrap_err()
            .kind(),
            ErrorKind::TimedOut
        );
        assert!(start.elapsed() < Duration::from_secs(1));
        reader.join().unwrap();
        let (read, write) = blocking_pipe();
        drop(read);
        assert_eq!(
            write_verified_pipe(
                write,
                bytes.clone(),
                Arc::new(AtomicBool::new(false)),
                Instant::now() + Duration::from_secs(1)
            )
            .unwrap_err()
            .kind(),
            ErrorKind::BrokenPipe
        );
        let cancel = Arc::new(AtomicBool::new(false));
        let mut readers = Vec::new();
        for _ in 0..4 {
            let (read, write) = blocking_pipe();
            readers.push(read);
            start_verified_send(write, bytes.clone(), cancel.clone()).unwrap();
        }
        assert_eq!(ACTIVE_VERIFIED_SENDS.load(Ordering::Acquire), 4);
        let (_read, write) = blocking_pipe();
        assert!(start_verified_send(write, bytes.clone(), cancel.clone()).is_err());
        assert_eq!(Arc::strong_count(&bytes), 5); // Shared payload, not four full copies.
        cancel.store(true, Ordering::Release);
        let end = Instant::now() + Duration::from_secs(1);
        while ACTIVE_VERIFIED_SENDS.load(Ordering::Acquire) != 0 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(ACTIVE_VERIFIED_SENDS.load(Ordering::Acquire), 0);
        assert_eq!(Arc::strong_count(&bytes), 1);
        drop(readers);
    }
    #[test]
    fn dispatched_authority_changes_while_final_worker_is_held_revoke_ack() {
        use crate::linux::verified_clipboard::{VerificationState, VerifiedClipboardError as E};
        use wayland_client::Proxy;
        for event in [
            "selection",
            "null selection",
            "source cancelled",
            "focus leave",
        ] {
            let (socket, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
            let connection = Connection::from_socket(socket).unwrap();
            let event_loop = calloop::EventLoop::<()>::try_new().unwrap();
            let mut clipboard = Clipboard::new(connection.clone(), event_loop.handle());
            let state = VerificationState::default();
            let transfer = state.begin(100, Duration::from_secs(1)).unwrap();
            let (marker, ready) = clipboard
                .stage_verified(Arc::from(&b"actual payload"[..]), transfer.clone())
                .unwrap();
            let mut own_offer =
                DataOffer::new(WlDataOffer::inert(connection.backend().downgrade()));
            own_offer.add_mime_type(marker);
            // Exercise the actual Selection handler, including readiness consumption.
            clipboard.set_offer(Some(own_offer));
            assert_eq!(futures::executor::block_on(ready).unwrap(), Ok(()));
            assert!(state.is_current(&transfer.token));
            // Transport is complete; the final digest worker is held at a barrier.
            let (resume, held) = std::sync::mpsc::channel();
            let worker_transfer = transfer.clone();
            let worker = std::thread::spawn(move || {
                held.recv().unwrap();
                worker_transfer.check()
            });
            match event {
                "selection" => clipboard.set_offer(Some(DataOffer::new(WlDataOffer::inert(
                    connection.backend().downgrade(),
                )))),
                "null selection" => clipboard.set_offer(None),
                "source cancelled" => clipboard.cancel_verified_source(&transfer.token),
                "focus leave" => clipboard.verified_focus_lost(),
                _ => unreachable!(),
            }
            resume.send(()).unwrap();
            assert_eq!(worker.join().unwrap(), Err(E::Cancelled), "{event}");
            assert!(!state.is_current(&transfer.token), "{event}");
            // A focus return/new offer cannot resurrect the old cancellation.
            clipboard.verified_authority.bind(transfer.clone());
            assert_eq!(transfer.check(), Err(E::Cancelled));
        }
    }
    #[test]
    fn actual_pipe_rejects_oversize_invalid_utf8_and_absolute_trickle_deadline() {
        use crate::linux::verified_clipboard::{VerificationState, VerifiedClipboardError as E};
        use std::time::{Duration, Instant};
        for (bytes, cap, expected) in [
            (vec![b'a'; 5], 4, E::TooLarge),
            (vec![0xff], 4, E::InvalidText),
        ] {
            let pipe = Pipe::new().unwrap();
            let mut writer = pipe.write;
            writer.write_all(&bytes).unwrap();
            drop(writer);
            let state = VerificationState::default();
            let transfer = state.begin(cap, Duration::from_secs(1)).unwrap();
            assert_eq!(read_verified_pipe(pipe.read, transfer), Err(expected));
        }
        let pipe = Pipe::new().unwrap();
        let writer = std::thread::spawn(move || {
            let mut writer = pipe.write;
            for _ in 0..50 {
                if writer.write_all(b"a").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let state = VerificationState::default();
        let transfer = state.begin(100, Duration::from_millis(30)).unwrap();
        let start = Instant::now();
        assert_eq!(read_verified_pipe(pipe.read, transfer), Err(E::Deadline));
        assert!(start.elapsed() < Duration::from_secs(1));
        writer.join().unwrap();
    }

    #[test]
    fn selected_offer_is_owned_outside_dnd_churn_and_retained_during_receive() {
        let selection = Rc::new("selection");
        let mut pending = vec![selection.clone(), Rc::new("drag-1")];
        let current = take_selection_offer(&mut pending, |offer| **offer == "selection").unwrap();
        assert_eq!(pending.len(), 1);
        let in_flight_receive = current.clone();
        for label in ["drag-2", "drag-3", "drag-4", "drag-5"] {
            pending.push(Rc::new(label));
            if pending.len() > 2 {
                pending.remove(0);
            }
        }
        assert_eq!(Rc::strong_count(&selection), 3);
        drop(current); // A subsequent Selection event replaces the current offer.
        assert_eq!(Rc::strong_count(&selection), 2);
        assert_eq!(*in_flight_receive, "selection");
        drop(in_flight_receive);
        assert_eq!(Rc::strong_count(&selection), 1);
    }
}
