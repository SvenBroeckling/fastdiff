//! The local endpoint: newline-delimited JSON-RPC over a Unix domain socket,
//! or over loopback TCP on Windows. The stdio bridge connects to it.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{Shutdown, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::Value;

use crate::session::Session;

#[cfg(unix)]
pub(crate) type Stream = std::os::unix::net::UnixStream;
#[cfg(unix)]
type Listener = std::os::unix::net::UnixListener;
#[cfg(windows)]
pub(crate) type Stream = std::net::TcpStream;
#[cfg(windows)]
type Listener = std::net::TcpListener;

/// Environment variable that overrides [`default_local_endpoint`].
pub const ENDPOINT_ENV: &str = "FASTDIFF_MCP_ENDPOINT";

/// Where `fastdiff --mcp` (the stdio bridge) finds the running GUI.
///
/// On Unix this is the path of a Unix domain socket. On Windows it is the
/// path of a small file that holds the port of a loopback TCP listener.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalEndpoint {
    path: PathBuf,
}

impl LocalEndpoint {
    /// An endpoint at the given path (socket on Unix, port file on Windows).
    pub fn new(path: impl Into<PathBuf>) -> Self {
        LocalEndpoint { path: path.into() }
    }

    /// The socket path (Unix) or port file path (Windows).
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Connects to a server listening on this endpoint.
    #[cfg(unix)]
    pub(crate) fn connect(&self) -> io::Result<Stream> {
        Stream::connect(&self.path)
    }

    /// Connects to a server listening on this endpoint.
    #[cfg(windows)]
    pub(crate) fn connect(&self) -> io::Result<Stream> {
        let port = read_port(&self.path)?;
        let addr = SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port));
        Stream::connect_timeout(&addr, Duration::from_secs(2))
    }
}

/// The endpoint used when the user configured none.
///
/// The environment variable `FASTDIFF_MCP_ENDPOINT` (a path) wins if set.
/// Otherwise on Unix it is `$XDG_RUNTIME_DIR/fastdiff-mcp.sock`, or
/// `<temp dir>/fastdiff-mcp-<uid>.sock` without `XDG_RUNTIME_DIR`. On Windows
/// it is `%TEMP%\fastdiff-mcp.port`.
pub fn default_local_endpoint() -> LocalEndpoint {
    match env::var_os(ENDPOINT_ENV) {
        Some(path) if !path.is_empty() => LocalEndpoint::new(path),
        _ => platform_default(),
    }
}

#[cfg(unix)]
fn platform_default() -> LocalEndpoint {
    unsafe extern "C" {
        safe fn getuid() -> u32;
    }
    match env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) if !dir.is_empty() => {
            LocalEndpoint::new(Path::new(&dir).join("fastdiff-mcp.sock"))
        }
        _ => LocalEndpoint::new(env::temp_dir().join(format!("fastdiff-mcp-{}.sock", getuid()))),
    }
}

#[cfg(windows)]
fn platform_default() -> LocalEndpoint {
    LocalEndpoint::new(env::temp_dir().join("fastdiff-mcp.port"))
}

#[cfg(windows)]
fn read_port(path: &Path) -> io::Result<u16> {
    fs::read_to_string(path)?
        .trim()
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad port file"))
}

/// What identifies the endpoint file this server created, so that stop
/// removes it only if nobody replaced it in the meantime.
#[cfg(unix)]
type FileMark = (u64, u64);
#[cfg(windows)]
type FileMark = u16;

#[cfg(unix)]
fn bind(endpoint: &LocalEndpoint) -> io::Result<(Listener, FileMark)> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let path = endpoint.path();
    let listener = match Listener::bind(path) {
        Ok(listener) => listener,
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
            if endpoint.connect().is_ok() {
                return Err(in_use(path));
            }
            // A socket file left behind by a process that is gone.
            fs::remove_file(path)?;
            Listener::bind(path)?
        }
        Err(e) => return Err(e),
    };
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    let meta = fs::metadata(path)?;
    Ok((listener, (meta.dev(), meta.ino())))
}

#[cfg(windows)]
fn bind(endpoint: &LocalEndpoint) -> io::Result<(Listener, FileMark)> {
    if endpoint.connect().is_ok() {
        return Err(in_use(endpoint.path()));
    }
    let listener = Listener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
    let port = listener.local_addr()?.port();
    fs::write(endpoint.path(), port.to_string())?;
    Ok((listener, port))
}

fn in_use(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::AddrInUse,
        format!("another server already listens on {}", path.display()),
    )
}

/// Removes the endpoint file if it is still the one this server created.
#[cfg(unix)]
fn remove_endpoint_file(path: &Path, mark: FileMark) {
    use std::os::unix::fs::MetadataExt;
    if let Ok(meta) = fs::metadata(path)
        && (meta.dev(), meta.ino()) == mark
    {
        let _ = fs::remove_file(path);
    }
}

#[cfg(windows)]
fn remove_endpoint_file(path: &Path, mark: FileMark) {
    if read_port(path).ok() == Some(mark) {
        let _ = fs::remove_file(path);
    }
}

type Connections = Arc<Mutex<HashMap<u64, Stream>>>;

/// A running local endpoint listener.
pub(crate) struct LocalServer {
    endpoint: LocalEndpoint,
    mark: FileMark,
    stopping: Arc<AtomicBool>,
    connections: Connections,
    /// Receives a message when the listener thread has ended.
    finished: mpsc::Receiver<()>,
    #[cfg(windows)]
    addr: SocketAddr,
    stopped: bool,
}

impl LocalServer {
    /// Binds the endpoint and starts the listener thread.
    pub(crate) fn start(endpoint: LocalEndpoint, session: Arc<Session>) -> io::Result<Self> {
        let (listener, mark) = bind(&endpoint)?;
        #[cfg(windows)]
        let addr = listener.local_addr()?;
        let stopping = Arc::new(AtomicBool::new(false));
        let connections = Connections::default();
        let (done, finished) = mpsc::channel();
        let thread_stopping = stopping.clone();
        let thread_connections = connections.clone();
        let spawned = thread::Builder::new()
            .name("mcp-local-accept".into())
            .spawn(move || {
                accept_loop(listener, session, thread_stopping, thread_connections);
                let _ = done.send(());
            });
        if let Err(e) = spawned {
            remove_endpoint_file(endpoint.path(), mark);
            return Err(e);
        }
        log::info!(
            "MCP local endpoint listening on {}",
            endpoint.path().display()
        );
        Ok(LocalServer {
            endpoint,
            mark,
            stopping,
            connections,
            finished,
            #[cfg(windows)]
            addr,
            stopped: false,
        })
    }

    /// The loopback address of the listener (Windows only).
    pub(crate) fn local_addr(&self) -> Option<SocketAddr> {
        #[cfg(windows)]
        return Some(self.addr);
        #[cfg(not(windows))]
        None
    }

    /// Stops accepting, closes all connections and removes the endpoint file.
    pub(crate) fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        {
            let open = self.connections.lock().unwrap();
            self.stopping.store(true, Ordering::SeqCst);
            for stream in open.values() {
                let _ = stream.shutdown(Shutdown::Both);
            }
        }
        // Wake the blocking accept with a connection of our own.
        #[cfg(unix)]
        let woken = self.endpoint.connect();
        #[cfg(windows)]
        let woken = Stream::connect_timeout(&self.addr, Duration::from_secs(2));
        if woken.is_ok() && self.finished.recv_timeout(Duration::from_secs(2)).is_err() {
            log::warn!("MCP local listener did not stop in time");
        }
        remove_endpoint_file(self.endpoint.path(), self.mark);
    }
}

impl Drop for LocalServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn accept_loop(
    listener: Listener,
    session: Arc<Session>,
    stopping: Arc<AtomicBool>,
    connections: Connections,
) {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    for stream in listener.incoming() {
        if stopping.load(Ordering::SeqCst) {
            break;
        }
        let stream = match stream {
            Ok(stream) => stream,
            Err(e) => {
                log::warn!("MCP local accept failed: {e}");
                thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        match stream.try_clone() {
            Ok(clone) => {
                // Checked under the lock, so stop() sees every connection.
                let mut open = connections.lock().unwrap();
                if stopping.load(Ordering::SeqCst) {
                    break;
                }
                open.insert(id, clone);
            }
            Err(e) => {
                log::warn!("MCP local connection: {e}");
                continue;
            }
        }
        let session = session.clone();
        let connections = connections.clone();
        let spawned = thread::Builder::new()
            .name("mcp-local-conn".into())
            .spawn(move || {
                if let Err(e) = serve_connection(stream, &session) {
                    log::debug!("MCP local connection ended: {e}");
                }
                connections.lock().unwrap().remove(&id);
            });
        if let Err(e) = spawned {
            log::warn!("MCP local connection thread: {e}");
        }
    }
}

/// Reads one JSON-RPC message per line and writes one response per line.
///
/// Tool calls and batches run on their own thread, so a slow tool does not
/// hold up pings or other requests. Their responses may come out of order,
/// which JSON-RPC allows.
fn serve_connection(stream: Stream, session: &Arc<Session>) -> io::Result<()> {
    let id = crate::http::new_session_id();
    let result = serve_lines(stream, session, &id);
    session.forget(&id);
    result
}

fn serve_lines(stream: Stream, session: &Arc<Session>, id: &str) -> io::Result<()> {
    let writer = Arc::new(Mutex::new(stream.try_clone()?));
    let mut reader = BufReader::new(stream);
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        let text = String::from_utf8_lossy(&line);
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let message = match serde_json::from_str::<Value>(text) {
            Ok(message) => message,
            Err(_) => {
                if let Some(response) = session.handle_text_from(text, Some(id)) {
                    write_line(&writer, &response)?;
                }
                continue;
            }
        };
        let slow = message.is_array() || message["method"] == "tools/call";
        if slow {
            let session = session.clone();
            let writer = writer.clone();
            let id = id.to_owned();
            thread::Builder::new()
                .name("mcp-local-call".into())
                .spawn(move || {
                    if let Some(response) = session.handle_value_from(message, Some(&id))
                        && let Err(e) = write_line(&writer, &response.to_string())
                    {
                        log::debug!("MCP local write failed: {e}");
                    }
                })?;
        } else if let Some(response) = session.handle_value_from(message, Some(id)) {
            write_line(&writer, &response.to_string())?;
        }
    }
}

fn write_line(writer: &Mutex<Stream>, text: &str) -> io::Result<()> {
    let mut stream = writer.lock().unwrap();
    let mut buffer = Vec::with_capacity(text.len() + 1);
    buffer.extend_from_slice(text.as_bytes());
    buffer.push(b'\n');
    stream.write_all(&buffer)?;
    stream.flush()
}
