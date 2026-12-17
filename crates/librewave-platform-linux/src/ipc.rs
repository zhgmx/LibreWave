use librewave_core::Command;
use librewave_ipc::{
    CodecError, IpcError, IpcErrorKind, MAX_FRAME_SIZE, PROTOCOL_VERSION, RequestEnvelope,
    Response, ResponseEnvelope, decode_request, decode_response, encode_request, encode_response,
    process_request,
};
use std::cell::Cell;
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const TICK_INTERVAL: Duration = Duration::from_millis(5);
const MAX_IDLE_WAIT: Duration = Duration::from_millis(100);
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub enum ClientError {
    Connection { path: PathBuf, message: String },
    PermissionDenied,
    VersionMismatch { expected: u16, actual: u16 },
    Protocol(String),
    Remote(IpcError),
}

impl fmt::Display for ClientError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connection { path, message } => {
                write!(formatter, "could not connect to {}: {message}", path.display())
            }
            Self::PermissionDenied => formatter.write_str("the daemon denied local-user access"),
            Self::VersionMismatch { expected, actual } => {
                write!(formatter, "protocol version mismatch: client {expected}, daemon {actual}")
            }
            Self::Protocol(message) => write!(formatter, "invalid daemon response: {message}"),
            Self::Remote(error) => formatter.write_str(&error.message),
        }
    }
}

impl std::error::Error for ClientError {}

#[derive(Clone, Debug)]
pub struct Client {
    socket_path: PathBuf,
    next_request_id: u64,
}

impl Client {
    #[must_use]
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self { socket_path: socket_path.into(), next_request_id: 1 }
    }

    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// # Errors
    /// Returns a connection, permission, version, protocol, or daemon error when the request
    /// cannot be completed.
    pub fn request(&mut self, command: Command) -> Result<Response, ClientError> {
        let request_id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1);
        let mut stream = UnixStream::connect(&self.socket_path).map_err(|error| {
            let message = error.to_string();
            if error.kind() == io::ErrorKind::PermissionDenied {
                ClientError::PermissionDenied
            } else {
                ClientError::Connection { path: self.socket_path.clone(), message }
            }
        })?;
        stream.set_nonblocking(true).map_err(|error| ClientError::Connection {
            path: self.socket_path.clone(),
            message: error.to_string(),
        })?;
        let request = RequestEnvelope { version: PROTOCOL_VERSION, request_id, command };
        let frame = encode_request(&request)
            .map_err(|error| ClientError::Protocol(format!("could not encode request: {error}")))?;
        write_frame(&mut stream, frame, CONNECTION_TIMEOUT, &mut || {}).map_err(|error| {
            ClientError::Connection { path: self.socket_path.clone(), message: error.to_string() }
        })?;
        let payload = read_frame(&mut stream, CONNECTION_TIMEOUT, &mut || {}).map_err(|error| {
            ClientError::Connection { path: self.socket_path.clone(), message: error.to_string() }
        })?;
        let response =
            decode_response(&payload).map_err(|error| ClientError::Protocol(error.to_string()))?;
        if response.version != PROTOCOL_VERSION {
            return Err(ClientError::VersionMismatch {
                expected: PROTOCOL_VERSION,
                actual: response.version,
            });
        }
        if response.request_id != request_id {
            return Err(ClientError::Protocol(format!(
                "response ID {} does not match request {request_id}",
                response.request_id
            )));
        }
        match response.result {
            Ok(response) => Ok(response),
            Err(error) if error.kind == IpcErrorKind::PermissionDenied => {
                Err(ClientError::PermissionDenied)
            }
            Err(error) => Err(ClientError::Remote(error)),
        }
    }
}

#[must_use]
pub fn default_socket_path() -> PathBuf {
    if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        return PathBuf::from(runtime_dir).join("librewave.sock");
    }
    PathBuf::from(format!("/run/user/{}/librewave.sock", current_uid()))
}

#[must_use]
pub fn configured_socket_path() -> PathBuf {
    std::env::var_os("LIBREWAVE_SOCKET").map_or_else(default_socket_path, PathBuf::from)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PeerCredentials {
    pub pid: i32,
    pub uid: u32,
    pub gid: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PeerCredentialPolicy {
    allowed_uid: u32,
}

impl PeerCredentialPolicy {
    #[must_use]
    pub const fn for_uid(uid: u32) -> Self {
        Self { allowed_uid: uid }
    }

    #[must_use]
    pub fn current_user() -> Self {
        Self::for_uid(current_uid())
    }

    /// # Errors
    /// Returns a permission error when the peer user ID differs from the configured user ID.
    pub fn check(self, credentials: PeerCredentials) -> Result<(), IpcError> {
        if credentials.uid == self.allowed_uid {
            Ok(())
        } else {
            Err(IpcError::permission_denied())
        }
    }
}

/// # Errors
/// Returns the operating-system error when peer credentials cannot be read.
pub fn peer_credentials(stream: &UnixStream) -> io::Result<PeerCredentials> {
    let mut credentials = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut length =
        libc::socklen_t::try_from(std::mem::size_of::<libc::ucred>()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "peer credential size overflow")
        })?;
    // SAFETY: `credentials` is a valid writable buffer with its exact size,
    // and the descriptor is borrowed from the caller's live UnixStream.
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut credentials).cast(),
            &raw mut length,
        )
    };
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(PeerCredentials { pid: credentials.pid, uid: credentials.uid, gid: credentials.gid })
}

/// # Errors
/// Returns an I/O error when the frame cannot be read or the response cannot be written.
pub fn handle_connection<F>(
    stream: UnixStream,
    policy: PeerCredentialPolicy,
    handler: F,
) -> io::Result<()>
where
    F: FnOnce(Command) -> Result<Response, IpcError>,
{
    handle_connection_with_tick(stream, policy, CONNECTION_TIMEOUT, handler, &mut || {})
}

fn handle_connection_with_tick<F, T>(
    stream: UnixStream,
    policy: PeerCredentialPolicy,
    timeout: Duration,
    handler: F,
    tick: &mut T,
) -> io::Result<()>
where
    F: FnOnce(Command) -> Result<Response, IpcError>,
    T: FnMut(),
{
    let mut client = Connection::new(stream, policy, timeout, Instant::now())?;
    let mut handler = Some(handler);
    while !client.advance(
        |command| handler.take().expect("one request per connection")(command),
        tick,
        Instant::now,
    )? {
        client.transfer.wait(&client.stream)?;
    }
    Ok(())
}

struct Connection {
    stream: UnixStream,
    transfer: Transfer,
    timeout: Duration,
}

impl Connection {
    fn new(
        stream: UnixStream,
        policy: PeerCredentialPolicy,
        timeout: Duration,
        now: Instant,
    ) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        policy
            .check(peer_credentials(&stream)?)
            .map_err(|error| io::Error::new(io::ErrorKind::PermissionDenied, error))?;
        Ok(Self { stream, transfer: Transfer::new(Frame::Length([0; 4]), now + timeout), timeout })
    }

    fn advance(
        &mut self,
        handler: impl FnOnce(Command) -> Result<Response, IpcError>,
        tick: &mut impl FnMut(),
        now: impl Fn() -> Instant,
    ) -> io::Result<bool> {
        if !self.transfer.advance(&mut self.stream, tick, &now)? {
            return Ok(false);
        }
        let Frame::Payload(payload) = &self.transfer.frame else {
            return Ok(true);
        };
        let response = match decode_request(payload) {
            Ok(request) => process_request(request, handler),
            Err(error) => ResponseEnvelope::failure(
                0,
                IpcError { kind: IpcErrorKind::InvalidRequest, message: error.to_string() },
            ),
        };
        let frame = encode_response(&response).map_err(|error| codec_io_error(&error))?;
        self.transfer = Transfer::new(Frame::Outgoing(frame), now() + self.timeout);
        self.transfer.advance(&mut self.stream, tick, now)
    }
}

struct SocketClock {
    started: Instant,
    daemon_time: Cell<Duration>,
}

impl SocketClock {
    fn new() -> Self {
        Self { started: Instant::now(), daemon_time: Cell::new(Duration::ZERO) }
    }

    fn now(&self) -> Instant {
        self.started + self.started.elapsed().saturating_sub(self.daemon_time.get())
    }

    fn exclude<T>(&self, work: impl FnOnce() -> T) -> T {
        let start = Instant::now();
        let result = work();
        self.daemon_time.set(self.daemon_time.get() + start.elapsed());
        result
    }
}

/// # Errors
/// Returns a socket bind or accept error.
pub fn serve_with_tick<F, C, T, R, S>(
    socket_path: &Path,
    handler: F,
    mut control_tick: C,
    maintenance_tick: T,
    report_connection_error: R,
    should_shutdown: S,
) -> io::Result<()>
where
    F: FnMut(Command) -> Result<Response, IpcError>,
    C: FnMut(),
    T: FnMut(),
    R: FnMut(io::Error),
    S: FnMut() -> bool,
{
    serve_with_idle_deadline(
        socket_path,
        handler,
        || {
            control_tick();
            None
        },
        maintenance_tick,
        || None,
        report_connection_error,
        should_shutdown,
    )
}

/// # Errors
/// Returns a socket bind or accept error.
pub fn serve_with_idle_deadline<F, C, T, R, S>(
    socket_path: &Path,
    mut handler: F,
    mut control_tick: C,
    mut maintenance_tick: T,
    mut wakeup_fd: impl FnMut() -> Option<std::os::fd::RawFd>,
    mut report_connection_error: R,
    mut should_shutdown: S,
) -> io::Result<()>
where
    F: FnMut(Command) -> Result<Response, IpcError>,
    C: FnMut() -> Option<Instant>,
    T: FnMut(),
    R: FnMut(io::Error),
    S: FnMut() -> bool,
{
    const MAX_CONNECTIONS: usize = 16;
    const FRAME_TIMEOUT: Duration = Duration::from_millis(250);
    let listener = bind_private_socket(socket_path)?;
    listener.listener.set_nonblocking(true)?;
    let policy = PeerCredentialPolicy::current_user();
    let clock = SocketClock::new();
    let mut handler = |command| clock.exclude(|| handler(command));
    let mut control_tick = || clock.exclude(&mut control_tick);
    let mut maintenance_tick = || clock.exclude(&mut maintenance_tick);
    let mut report_connection_error = |error| clock.exclude(|| report_connection_error(error));
    let mut connections: Vec<Connection> = Vec::with_capacity(MAX_CONNECTIONS);
    let mut descriptors = Vec::with_capacity(MAX_CONNECTIONS + 2);
    while !should_shutdown() {
        let ran_control_tick = connections.is_empty();
        let idle_deadline = if ran_control_tick {
            control_tick()
        } else {
            maintenance_tick();
            None
        };
        descriptors.clear();
        let mut timeout = idle_deadline
            .map_or(TICK_INTERVAL, |deadline| deadline.saturating_duration_since(Instant::now()));
        let now = clock.now();
        for connection in &connections {
            timeout = timeout.min(connection.transfer.deadline.saturating_duration_since(now));
            descriptors.push(libc::pollfd {
                fd: connection.stream.as_raw_fd(),
                events: connection.transfer.events(),
                revents: 0,
            });
        }
        let accepting = connections.len() < MAX_CONNECTIONS;
        if accepting {
            descriptors.push(libc::pollfd {
                fd: listener.listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if let Some(fd) = wakeup_fd() {
            descriptors.push(libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
        }
        wait_ready(&mut descriptors, timeout)?;
        let mut stopping = should_shutdown();
        let mut events = descriptors.iter().map(|fd| fd.revents != 0);
        connections.retain_mut(|connection| {
            if stopping
                || (events.next() != Some(true) && clock.now() < connection.transfer.deadline)
            {
                return true;
            }
            let pending =
                match connection.advance(&mut handler, &mut maintenance_tick, || clock.now()) {
                    Ok(complete) => !complete,
                    Err(error) => {
                        report_connection_error(error);
                        false
                    }
                };
            stopping = should_shutdown();
            pending
        });
        if stopping {
            break;
        }
        if !accepting || events.next() != Some(true) {
            continue;
        }
        if !ran_control_tick || idle_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            control_tick();
            if should_shutdown() {
                break;
            }
        }
        let stream = match listener.listener.accept() {
            Ok((stream, _)) => stream,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        };
        let result = Connection::new(stream, policy, FRAME_TIMEOUT, clock.now()).and_then(
            |mut connection| {
                if !connection.advance(&mut handler, &mut maintenance_tick, || clock.now())? {
                    connections.push(connection);
                }
                Ok(())
            },
        );
        if let Err(error) = result {
            report_connection_error(error);
        }
    }
    remove_owned_socket(&listener.path, listener.identity)
}

fn wait_ready(fds: &mut [libc::pollfd], timeout: Duration) -> io::Result<()> {
    let count = libc::nfds_t::try_from(fds.len()).map_err(io::Error::other)?;
    let timeout = libc::timespec {
        tv_sec: 0,
        tv_nsec: timeout.min(MAX_IDLE_WAIT).subsec_nanos().cast_signed().into(),
    };
    // SAFETY: the writable slice covers all descriptors and the timeout lives through the call.
    if unsafe { libc::ppoll(fds.as_mut_ptr(), count, &raw const timeout, std::ptr::null()) } < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(())
}

enum Frame {
    Length([u8; 4]),
    Payload(Vec<u8>),
    Outgoing(Vec<u8>),
}

struct Transfer {
    frame: Frame,
    offset: usize,
    deadline: Instant,
}

impl Transfer {
    fn new(frame: Frame, deadline: Instant) -> Self {
        Self { frame, offset: 0, deadline }
    }

    fn events(&self) -> i16 {
        match self.frame {
            Frame::Length(_) | Frame::Payload(_) => libc::POLLIN,
            Frame::Outgoing(_) => libc::POLLOUT,
        }
    }

    fn advance(
        &mut self,
        stream: &mut (impl Read + Write),
        tick: &mut impl FnMut(),
        mut now: impl FnMut() -> Instant,
    ) -> io::Result<bool> {
        loop {
            remaining(self.deadline, now())?;
            let (length, result) = match &mut self.frame {
                Frame::Length(bytes) => (bytes.len(), stream.read(&mut bytes[self.offset..])),
                Frame::Payload(bytes) if bytes.is_empty() => return Ok(true),
                Frame::Payload(bytes) => (bytes.len(), stream.read(&mut bytes[self.offset..])),
                Frame::Outgoing(bytes) => (bytes.len(), stream.write(&bytes[self.offset..])),
            };
            match result {
                Ok(0) if matches!(self.frame, Frame::Outgoing(_)) => {
                    return Err(io::ErrorKind::WriteZero.into());
                }
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        CodecError::Truncated.to_string(),
                    ));
                }
                Ok(count) => self.offset += count,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => return Err(error),
            }
            tick();
            remaining(self.deadline, now())?;
            if self.offset < length {
                return Ok(false);
            }
            let Frame::Length(header) = self.frame else {
                return Ok(true);
            };
            let size = u32::from_be_bytes(header) as usize;
            if size > MAX_FRAME_SIZE {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    CodecError::FrameTooLarge(size).to_string(),
                ));
            }
            self.frame = Frame::Payload(vec![0; size]);
            self.offset = 0;
        }
    }

    fn finish(mut self, stream: &mut UnixStream, tick: &mut impl FnMut()) -> io::Result<Frame> {
        while !self.advance(stream, tick, Instant::now)? {
            self.wait(stream)?;
        }
        Ok(self.frame)
    }

    fn wait(&self, stream: &UnixStream) -> io::Result<()> {
        let fd = libc::pollfd { fd: stream.as_raw_fd(), events: self.events(), revents: 0 };
        wait_ready(&mut [fd], remaining(self.deadline, Instant::now())?.min(TICK_INTERVAL))
    }
}

fn read_frame(
    stream: &mut UnixStream,
    timeout: Duration,
    tick: &mut impl FnMut(),
) -> io::Result<Vec<u8>> {
    let transfer = Transfer::new(Frame::Length([0; 4]), Instant::now() + timeout);
    let Frame::Payload(payload) = transfer.finish(stream, tick)? else {
        unreachable!("a complete incoming frame contains the payload")
    };
    Ok(payload)
}

fn write_frame(
    stream: &mut UnixStream,
    frame: Vec<u8>,
    timeout: Duration,
    tick: &mut impl FnMut(),
) -> io::Result<()> {
    Transfer::new(Frame::Outgoing(frame), Instant::now() + timeout).finish(stream, tick)?;
    Ok(())
}

fn remaining(deadline: Instant, now: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(now)
        .filter(|left| !left.is_zero())
        .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "IPC frame deadline expired"))
}

fn codec_io_error(error: &CodecError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}

struct OwnedListener {
    listener: UnixListener,
    path: PathBuf,
    identity: SocketIdentity,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SocketIdentity {
    device: u64,
    inode: u64,
}

fn socket_identity(metadata: &std::fs::Metadata) -> SocketIdentity {
    SocketIdentity { device: metadata.dev(), inode: metadata.ino() }
}

impl OwnedListener {
    fn bind(path: &Path) -> io::Result<Self> {
        let listener = UnixListener::bind(path)?;
        let identity = socket_identity(&fs::symlink_metadata(path)?);
        let owned = Self { listener, path: path.to_owned(), identity };
        if let Err(error) = fs::set_permissions(path, fs::Permissions::from_mode(0o600)) {
            drop(owned);
            return Err(error);
        }
        Ok(owned)
    }
}

impl Drop for OwnedListener {
    fn drop(&mut self) {
        let _ = remove_owned_socket(&self.path, self.identity);
    }
}

fn bind_private_socket(path: &Path) -> io::Result<OwnedListener> {
    match OwnedListener::bind(path) {
        Ok(listener) => Ok(listener),
        Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
            if reclaim_stale_socket(path)? {
                OwnedListener::bind(path)
            } else {
                Err(error)
            }
        }
        Err(error) => Err(error),
    }
}

fn reclaim_stale_socket(path: &Path) -> io::Result<bool> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
    };
    if !metadata.file_type().is_socket() || metadata.uid() != current_uid() {
        return Ok(false);
    }
    match UnixStream::connect(path) {
        Err(error) if is_stale_connection_error(&error) => {
            remove_owned_socket(path, socket_identity(&metadata))?;
            Ok(true)
        }
        Ok(_) | Err(_) => Ok(false),
    }
}

fn current_uid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and does not dereference a pointer.
    unsafe { libc::geteuid() }
}

fn remove_owned_socket(path: &Path, identity: SocketIdentity) -> io::Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if metadata.file_type().is_socket() && socket_identity(&metadata) == identity {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn is_stale_connection_error(error: &io::Error) -> bool {
    matches!(error.kind(), io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_current_wakeup_descriptor_interrupts_an_idle_socket_wait() {
        let path = std::env::temp_dir().join(format!("librewave-wake-{}.sock", std::process::id()));
        let streams =
            [UnixStream::pair().expect("first pair"), UnixStream::pair().expect("second pair")];
        let ticks = Cell::new(0usize);
        let start = Instant::now();
        serve_with_idle_deadline(
            &path,
            |_| panic!("no clients"),
            || {
                let tick = ticks.get();
                if tick > 0 {
                    (&streams[(tick - 1) % 2].0).read_exact(&mut [0]).expect("consume wakeup");
                }
                (&streams[tick % 2].1).write_all(&[1]).expect("signal next wakeup");
                ticks.set(tick + 1);
                Some(Instant::now() + Duration::from_secs(1))
            },
            || panic!("no partial requests"),
            || Some(streams[(ticks.get() - 1) % 2].0.as_raw_fd()),
            |error| panic!("unexpected socket error: {error}"),
            || ticks.get() == 20,
        )
        .expect("serve until all wakeups");
        assert!(start.elapsed() < Duration::from_millis(600));
        assert!(!path.exists());
    }

    #[test]
    fn termination_removes_owned_socket() {
        const CHILD: &str = "LIBREWAVE_SIGNAL_TEST_SOCKET";
        if let Some(path) = std::env::var_os(CHILD) {
            let signals = crate::shutdown::ShutdownSignals::install().expect("register signals");
            assert!(crate::shutdown::ShutdownSignals::install().is_err());
            serve_with_idle_deadline(
                Path::new(&path),
                |_| Ok(Response::Status { snapshot: librewave_core::Snapshot::empty() }),
                || Some(Instant::now() + Duration::from_secs(1)),
                || {},
                || None,
                |_| {},
                || signals.requested(),
            )
            .expect("serve until termination");
            return;
        }
        for signal in ["-TERM", "-INT"] {
            let root = std::env::temp_dir()
                .join(format!("librewave-signal-{}-{signal}", std::process::id()));
            fs::create_dir(&root).expect("fixture");
            let path = root.join("daemon.sock");
            let mut child =
                std::process::Command::new(std::env::current_exe().expect("test executable"))
                    .args([
                        "ipc::tests::termination_removes_owned_socket",
                        "--exact",
                        "--test-threads=1",
                    ])
                    .env(CHILD, &path)
                    .stdout(std::process::Stdio::null())
                    .spawn()
                    .expect("isolated signal server");
            let deadline = Instant::now() + Duration::from_secs(3);
            while !path.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(path.exists(), "isolated server did not bind");
            assert!(
                std::process::Command::new("kill")
                    .args([signal, &child.id().to_string()])
                    .status()
                    .expect("signal child")
                    .success()
            );
            let deadline = Instant::now() + Duration::from_secs(3);
            while child.try_wait().expect("child status").is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            if child.try_wait().expect("child status").is_none() {
                child.kill().expect("stop timed-out child");
            }
            assert!(child.wait().expect("child exit").success());
            assert!(!path.exists(), "terminated daemon left its socket");
            fs::remove_dir(root).expect("remove fixture");
        }
    }

    struct Trickle<'a>(&'a std::cell::Cell<Instant>);

    impl Read for Trickle<'_> {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            self.0.set(self.0.get() + Duration::from_millis(100));
            bytes[0] = b' ';
            Ok(1)
        }
    }

    impl Write for Trickle<'_> {
        fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
            self.0.set(self.0.get() + Duration::from_millis(100));
            Ok(1)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn trickled_reads_and_writes_keep_ticking_and_cannot_extend_deadlines() {
        for write in [false, true] {
            let start = Instant::now();
            let clock = std::cell::Cell::new(start);
            let mut trickle = Trickle(&clock);
            let mut ticks = 0;
            let deadline = start + Duration::from_millis(250);
            let frame = if write { Frame::Outgoing(vec![0; 8]) } else { Frame::Length([0; 4]) };
            let mut transfer = Transfer { frame, offset: 0, deadline };
            let result = loop {
                match transfer.advance(&mut trickle, &mut || ticks += 1, || clock.get()) {
                    Ok(false) => {}
                    result => break result,
                }
            };
            assert_eq!(result.expect_err("absolute timeout").kind(), io::ErrorKind::TimedOut);
            assert_eq!(ticks, 3);
            assert_eq!(clock.get() - start, Duration::from_millis(300));
        }
    }

    #[test]
    fn ready_clients_can_finish_while_another_client_pauses_sending_and_receiving() {
        const SIZE: usize = MAX_FRAME_SIZE / 2;
        let path =
            std::env::temp_dir().join(format!("librewave-overlap-{}.sock", std::process::id()));
        let mut errors = Vec::new();
        let mut commands = Vec::new();
        std::thread::scope(|scope| {
            let (ready, wait) = std::sync::mpsc::channel();
            let mut ready = Some(ready);
            let socket = &path;
            let client = scope.spawn(move || {
                wait.recv_timeout(Duration::from_secs(5)).expect("server bound");
                let frame = encode_request(&RequestEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: 42,
                    command: Command::GetDesktopDefaults,
                })
                .expect("encode");
                let mut slow = UnixStream::connect(socket).expect("first client");
                slow.write_all(&frame[..5]).expect("partial request");
                let mut fast = Client::new(socket);
                assert!(matches!(fast.request(Command::GetStatus), Ok(Response::Status { .. })));
                slow.write_all(&frame[5..]).expect("finish first request");
                slow.set_read_timeout(Some(Duration::from_secs(2))).expect("read deadline");
                let mut header = [0; 4];
                slow.read_exact(&mut header).expect("reply started");
                assert!(matches!(fast.request(Command::GetStatus), Ok(Response::Status { .. })));
                let mut payload = vec![0; u32::from_be_bytes(header) as usize];
                slow.read_exact(&mut payload).expect("resume reply");
                let reply = decode_response(&payload).expect("decode");
                assert_eq!(reply.request_id, 42);
                let Ok(Response::DesktopDefaults { defaults }) = reply.result else {
                    panic!("wrong reply")
                };
                assert_eq!(defaults.configured_sink, Some("a".repeat(SIZE)));
            });
            serve_with_tick(
                &path,
                |command| {
                    let response = match command {
                        Command::GetStatus => {
                            Response::Status { snapshot: librewave_core::Snapshot::empty() }
                        }
                        Command::GetDesktopDefaults => Response::DesktopDefaults {
                            defaults: librewave_core::DesktopDefaults {
                                configured_sink: Some("a".repeat(SIZE)),
                                ..Default::default()
                            },
                        },
                        _ => panic!("unexpected request"),
                    };
                    commands.push(command);
                    Ok(response)
                },
                || {
                    if let Some(sender) = ready.take() {
                        sender.send(()).expect("signal client");
                    }
                },
                || {},
                |error| errors.push(error),
                || client.is_finished(),
            )
            .expect("serve");
        });
        assert_eq!(errors.len(), 0, "{errors:?}");
        assert_eq!(commands, [Command::GetStatus, Command::GetDesktopDefaults, Command::GetStatus]);
        assert!(!path.exists());
    }

    #[test]
    fn partial_socket_writes_resume_from_the_first_unsent_byte() {
        let (mut server, mut client) = UnixStream::pair().expect("socket pair");
        server.set_nonblocking(true).expect("nonblocking server");
        let limit: libc::c_int = 4096;
        let size = libc::socklen_t::try_from(std::mem::size_of_val(&limit)).expect("integer size");
        // SAFETY: the socket is open and the pointer covers exactly one live option value.
        let result = unsafe {
            libc::setsockopt(
                server.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&raw const limit).cast(),
                size,
            )
        };
        assert_eq!(result, 0, "{}", io::Error::last_os_error());
        let bytes: Vec<_> = (0..=250_u8).cycle().take(64 * 1024).collect();
        let mut transfer =
            Transfer::new(Frame::Outgoing(bytes.clone()), Instant::now() + Duration::from_secs(2));
        let mut received = vec![0; bytes.len()];
        client.set_read_timeout(Some(Duration::from_secs(1))).expect("read deadline");
        let mut offset = 0;
        loop {
            let complete = transfer.advance(&mut server, &mut || {}, Instant::now).expect("write");
            assert!(transfer.offset > offset);
            client.read_exact(&mut received[offset..transfer.offset]).expect("drain socket");
            if complete {
                break;
            }
            offset = transfer.offset;
        }
        assert!(offset > 0, "reply should require multiple writes");
        assert_eq!(received, bytes);
    }

    fn dispatch_control_ticks(
        partial_clients: usize,
        stop_after: usize,
        first_command_time: Duration,
    ) -> Vec<usize> {
        use std::cell::{OnceCell, RefCell};

        let path = std::env::temp_dir().join(format!(
            "librewave-batch-{}-{partial_clients}-{stop_after}.sock",
            std::process::id()
        ));
        let frame = encode_request(&RequestEnvelope {
            version: PROTOCOL_VERSION,
            request_id: 7,
            command: Command::GetStatus,
        })
        .expect("request");
        let clients = OnceCell::new();
        let ticks = Cell::new(0);
        let mut resumed = false;
        let dispatched = RefCell::new(Vec::new());
        let deadline = Instant::now() + Duration::from_secs(2);
        serve_with_tick(
            &path,
            |_| {
                if dispatched.borrow().is_empty() && !first_command_time.is_zero() {
                    std::thread::sleep(first_command_time);
                }
                dispatched.borrow_mut().push(ticks.get());
                Ok(Response::Status { snapshot: librewave_core::Snapshot::empty() })
            },
            || {
                ticks.set(ticks.get() + 1);
                clients.get_or_init(|| {
                    (0..=partial_clients)
                        .map(|index| {
                            let mut client = UnixStream::connect(&path).expect("connect");
                            let bytes = if index < partial_clients { &frame[..1] } else { &frame };
                            client.write_all(bytes).expect("queue request");
                            client
                        })
                        .collect::<Vec<_>>()
                });
            },
            || {
                if !resumed && ticks.get() == partial_clients {
                    resumed = true;
                    for mut client in &clients.get().expect("connected")[..partial_clients] {
                        client.write_all(&frame[1..]).expect("finish pending frame");
                    }
                }
            },
            |error| panic!("connection failed: {error}"),
            || dispatched.borrow().len() >= stop_after || Instant::now() >= deadline,
        )
        .expect("serve queued requests");
        assert!(!path.exists());
        dispatched.into_inner()
    }

    #[test]
    fn completing_the_last_pending_request_keeps_control_work_before_the_next_accept() {
        assert_eq!(dispatch_control_ticks(1, 2, Duration::ZERO), [1, 2]);
    }

    #[test]
    fn shutdown_skips_other_ready_requests_and_the_queued_client() {
        assert_eq!(dispatch_control_ticks(2, 1, Duration::ZERO), [2]);
    }

    #[test]
    fn a_slow_command_does_not_expire_another_ready_request() {
        assert_eq!(dispatch_control_ticks(2, 3, Duration::from_millis(300)), [2, 2, 3]);
    }

    #[test]
    fn complete_private_request_preserves_response_and_runs_supervision() {
        let (server, mut client) = UnixStream::pair().expect("socket pair");
        let frame = encode_request(&RequestEnvelope {
            version: PROTOCOL_VERSION,
            request_id: 7,
            command: Command::GetStatus,
        })
        .expect("request");
        client.write_all(&frame).expect("send");
        let mut ticks = 0;
        handle_connection_with_tick(
            server,
            PeerCredentialPolicy::current_user(),
            Duration::from_secs(1),
            |_| Ok(Response::Status { snapshot: librewave_core::Snapshot::empty() }),
            &mut || ticks += 1,
        )
        .expect("serve");
        assert!(ticks >= 3);
        client.set_nonblocking(true).expect("nonblocking");
        let payload =
            read_frame(&mut client, Duration::from_secs(1), &mut || {}).expect("response");
        assert_eq!(decode_response(&payload).expect("decode").request_id, 7);
    }

    #[test]
    fn stalled_frame_keeps_running_maintenance_and_detects_hangup() {
        let (server, mut client) = UnixStream::pair().expect("socket pair");
        client.write_all(&[0, 0, 0, 4, b'{']).expect("partial payload");
        let mut ticks = 0;
        let error = handle_connection_with_tick(
            server,
            PeerCredentialPolicy::current_user(),
            Duration::from_secs(1),
            |_| panic!("incomplete request reached handler"),
            &mut || {
                ticks += 1;
                if ticks == 5 {
                    client.shutdown(std::net::Shutdown::Write).expect("hang up");
                }
            },
        )
        .expect_err("truncated request");
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn rejected_peer_is_authenticated_before_request_read() {
        let (server, _client) = UnixStream::pair().expect("create socket pair");
        let denied_uid = u32::from(current_uid() == 0);
        let error = handle_connection(server, PeerCredentialPolicy::for_uid(denied_uid), |_| {
            panic!("a rejected peer must not reach the request handler")
        })
        .expect_err("peer should be rejected");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn only_refused_or_missing_connections_are_stale() {
        assert!(is_stale_connection_error(&io::Error::new(
            io::ErrorKind::ConnectionRefused,
            "refused",
        )));
        assert!(is_stale_connection_error(&io::Error::new(io::ErrorKind::NotFound, "missing",)));
        assert!(!is_stale_connection_error(&io::Error::new(
            io::ErrorKind::PermissionDenied,
            "denied",
        )));
    }

    #[test]
    fn socket_cleanup_does_not_remove_a_non_socket_path() {
        let path = std::env::temp_dir().join(format!(
            "librewave-ipc-guard-{}-{}",
            std::process::id(),
            line!()
        ));
        std::fs::write(&path, b"user file").expect("create sentinel");
        let identity = socket_identity(&std::fs::symlink_metadata(&path).expect("stat sentinel"));
        remove_owned_socket(&path, identity).expect("inspect sentinel");
        assert!(path.exists());
        std::fs::remove_file(path).expect("remove sentinel");
    }

    #[test]
    fn socket_cleanup_requires_matching_device_and_inode() {
        let path = std::env::temp_dir().join(format!(
            "librewave-ipc-identity-{}-{}",
            std::process::id(),
            line!()
        ));
        std::fs::write(&path, b"user file").expect("create sentinel");
        let actual = socket_identity(&std::fs::symlink_metadata(&path).expect("stat sentinel"));
        let wrong_device = SocketIdentity { device: actual.device.saturating_add(1), ..actual };
        remove_owned_socket(&path, wrong_device).expect("inspect sentinel");
        assert!(path.exists());
        std::fs::remove_file(path).expect("remove sentinel");
    }
}
