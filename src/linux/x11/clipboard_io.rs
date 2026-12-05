//! Bounded X11 exchanges on dedicated connections. A stopped server must not
//! strand a transfer thread inside x11rb's otherwise blocking setup/reply waits.
use super::{Error, Result, into_unknown};
use crate::linux::verified_clipboard::Transfer;
use std::{
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    sync::Arc,
    time::Duration,
};
use x11rb::{
    connection::Connection,
    protocol::xproto::{ConnectionExt, CreateWindowAux, EventMask, WindowClass},
    reexports::x11rb_protocol::{parse_display::parse_display, xauth::get_auth},
    rust_connection::{DefaultStream, PollMode, RustConnection, Stream},
    utils::RawFdContainer,
};

pub(super) struct Endpoint {
    address: libc::sockaddr_storage,
    address_len: libc::socklen_t,
    screen: usize,
    auth_name: Vec<u8>,
    auth_data: Vec<u8>,
}
impl Endpoint {
    // Capture the already-established server address and authentication once,
    // during ordinary clipboard initialization; transfers do no DNS/file I/O.
    pub(super) fn capture(connection: &RustConnection, display: &str) -> Result<Self> {
        let mut address: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
        let mut address_len = std::mem::size_of_val(&address) as libc::socklen_t;
        if unsafe {
            libc::getpeername(
                connection.stream().as_raw_fd(),
                (&mut address as *mut libc::sockaddr_storage).cast(),
                &mut address_len,
            )
        } != 0
        {
            return Err(into_unknown(io::Error::last_os_error()));
        }
        let duplicate =
            unsafe { libc::fcntl(connection.stream().as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if duplicate < 0 {
            return Err(into_unknown(io::Error::last_os_error()));
        }
        let duplicate = unsafe { OwnedFd::from_raw_fd(duplicate) };
        let (_, (family, auth_address)) = match i32::from(address.ss_family) {
            libc::AF_UNIX => {
                DefaultStream::from_unix_stream(std::os::unix::net::UnixStream::from(duplicate))
            }
            libc::AF_INET | libc::AF_INET6 => {
                DefaultStream::from_tcp_stream(std::net::TcpStream::from(duplicate))
            }
            _ => return Err(Error::unknown("unsupported established X11 socket family")),
        }
        .map_err(into_unknown)?;
        let parsed = parse_display(Some(display)).map_err(into_unknown)?;
        let (auth_name, auth_data) = get_auth(family, &auth_address, parsed.display)
            .unwrap_or(None)
            .unwrap_or_default();
        Ok(Self {
            address,
            address_len,
            screen: parsed.screen.into(),
            auth_name,
            auth_data,
        })
    }
    pub(super) fn connect(&self, transfer: Arc<Transfer>) -> Result<Context> {
        check(&transfer).map_err(into_unknown)?;
        let raw = unsafe {
            libc::socket(
                i32::from(self.address.ss_family),
                libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                0,
            )
        };
        if raw < 0 {
            return Err(into_unknown(io::Error::last_os_error()));
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        loop {
            check(&transfer).map_err(into_unknown)?;
            let result = unsafe {
                libc::connect(
                    fd.as_raw_fd(),
                    (&self.address as *const libc::sockaddr_storage).cast(),
                    self.address_len,
                )
            };
            if result == 0 {
                break;
            }
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::EISCONN) => break,
                Some(libc::EINTR | libc::EAGAIN) => std::thread::sleep(Duration::from_millis(1)),
                Some(libc::EINPROGRESS | libc::EALREADY) => {
                    poll_fd(fd.as_raw_fd(), libc::POLLOUT, &transfer).map_err(into_unknown)?;
                    let mut pending = 0i32;
                    let mut len = std::mem::size_of_val(&pending) as libc::socklen_t;
                    if unsafe {
                        libc::getsockopt(
                            fd.as_raw_fd(),
                            libc::SOL_SOCKET,
                            libc::SO_ERROR,
                            (&mut pending as *mut i32).cast(),
                            &mut len,
                        )
                    } != 0
                    {
                        return Err(into_unknown(io::Error::last_os_error()));
                    }
                    if pending != 0 {
                        return Err(into_unknown(io::Error::from_raw_os_error(pending)));
                    }
                    break;
                }
                _ => return Err(into_unknown(error)),
            }
        }
        let (stream, _) = match i32::from(self.address.ss_family) {
            libc::AF_UNIX => {
                DefaultStream::from_unix_stream(std::os::unix::net::UnixStream::from(fd))
            }
            _ => DefaultStream::from_tcp_stream(std::net::TcpStream::from(fd)),
        }
        .map_err(into_unknown)?;
        let conn = RustConnection::connect_to_stream_with_auth_info(
            DeadlineStream {
                stream,
                transfer: parking_lot::RwLock::new(Some(transfer)),
            },
            self.screen,
            self.auth_name.clone(),
            self.auth_data.clone(),
        )
        .map_err(into_unknown)?;
        let screen = &conn.setup().roots[self.screen];
        let win_id = conn.generate_id().map_err(into_unknown)?;
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            win_id,
            screen.root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::COPY_FROM_PARENT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new()
                .event_mask(EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY),
        )
        .map_err(into_unknown)?;
        conn.flush().map_err(into_unknown)?;
        Ok(Context { conn, win_id })
    }
}
pub(super) struct Context {
    pub conn: RustConnection<DeadlineStream>,
    pub win_id: u32,
}
pub(super) struct DeadlineStream {
    stream: DefaultStream,
    transfer: parking_lot::RwLock<Option<Arc<Transfer>>>,
}
impl Context {
    pub(super) fn idle(&self) {
        *self.conn.stream().transfer.write() = None;
    }
    pub(super) fn limit(&self, transfer: Arc<Transfer>) {
        *self.conn.stream().transfer.write() = Some(transfer);
    }
}
fn check(transfer: &Transfer) -> io::Result<()> {
    transfer
        .check()
        .map_err(|error| io::Error::new(io::ErrorKind::TimedOut, error.to_string()))
}
fn poll_fd(fd: i32, events: i16, transfer: &Transfer) -> io::Result<()> {
    loop {
        check(transfer)?;
        let timeout = transfer
            .deadline
            .saturating_duration_since(std::time::Instant::now())
            .min(Duration::from_millis(25))
            .as_millis()
            .max(1) as i32;
        let mut poll = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        let result = unsafe { libc::poll(&mut poll, 1, timeout) };
        if result > 0 {
            check(transfer)?;
            return Ok(());
        }
        if result < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return Err(io::Error::last_os_error());
        }
    }
}
impl Stream for DeadlineStream {
    fn poll(&self, mode: PollMode) -> io::Result<()> {
        let transfer = self
            .transfer
            .read()
            .clone()
            .ok_or_else(|| io::Error::other("unbounded clipboard wait refused"))?;
        poll_fd(
            self.stream.as_raw_fd(),
            (if mode.readable() { libc::POLLIN } else { 0 })
                | (if mode.writable() { libc::POLLOUT } else { 0 }),
            &transfer,
        )
    }
    fn read(&self, buf: &mut [u8], fds: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        if let Some(transfer) = self.transfer.read().as_ref() {
            check(transfer)?;
        }
        self.stream.read(buf, fds)
    }
    fn write(&self, buf: &[u8], fds: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        if let Some(transfer) = self.transfer.read().as_ref() {
            check(transfer)?;
        }
        self.stream.write(buf, fds)
    }
    fn write_vectored(
        &self,
        bufs: &[io::IoSlice<'_>],
        fds: &mut Vec<RawFdContainer>,
    ) -> io::Result<usize> {
        if let Some(transfer) = self.transfer.read().as_ref() {
            check(transfer)?;
        }
        self.stream.write_vectored(bufs, fds)
    }
}
