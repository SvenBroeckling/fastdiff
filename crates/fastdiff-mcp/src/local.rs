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
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

use crate::OpenRequest;
use crate::session::{CLIENT_HELLO, OPEN_CLOSED, OPEN_REQUEST, Session, codes, error_response_for};

#[cfg(unix)]
pub(crate) type Stream = std::os::unix::net::UnixStream;
#[cfg(unix)]
type Listener = std::os::unix::net::UnixListener;
#[cfg(windows)]
pub(crate) type Stream = std::net::TcpStream;
#[cfg(windows)]
type Listener = std::net::TcpListener;

/// How long a connection that ended waits for its tool calls to be handled
/// before it reports its end anyway (see [`Session::with_ended`]).
const END_WAIT: Duration = Duration::from_secs(5);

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

    /// Connects to a server listening on this endpoint. Only to a socket of
    /// this user: one of another user (who could create it first in a shared
    /// temp dir) gives [`io::ErrorKind::PermissionDenied`].
    #[cfg(unix)]
    pub(crate) fn connect(&self) -> io::Result<Stream> {
        check_owner(&self.path, getuid())?;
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
unsafe extern "C" {
    safe fn getuid() -> u32;
}

/// Whether `path` is a socket owned by user `uid`: else PermissionDenied.
/// A path that does not exist gives NotFound, as connecting would.
#[cfg(unix)]
fn check_owner(path: &Path, uid: u32) -> io::Result<()> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_socket() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} is not a socket", path.display()),
        ));
    }
    if meta.uid() != uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} belongs to user {}, not to this user ({uid})", path.display(), meta.uid()),
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn platform_default() -> LocalEndpoint {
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
            match endpoint.connect() {
                Ok(_) => return Err(in_use(path)),
                // Another user's socket, or no socket at all: not ours to remove.
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return Err(e),
                Err(_) => {}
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

    /// How many connections are open (bridges, hand-overs from the command
    /// line, and for a moment the probes of other fastdiffs).
    pub(crate) fn connections(&self) -> usize {
        self.connections.lock().unwrap_or_else(|e| e.into_inner()).len()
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
                if let Err(e) = serve_connection(stream, &session, END_WAIT) {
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
///
/// When the connection ends, its end is reported (see [`Session::forget`])
/// only after the tool calls it started have been handled, at most
/// `end_wait` later. The app gets calls and ends on separate channels; this
/// way it never sees a connection end before one of its calls.
///
/// A connection that ends without sending a line is not reported at all.
/// Those are probes: [`bind`] connects to see whether a server is alive, so
/// every fastdiff that finds the endpoint taken (another window, or another
/// test app of the same process) would otherwise send the app an end.
fn serve_connection(stream: Stream, session: &Arc<Session>, end_wait: Duration) -> io::Result<()> {
    let id = crate::http::new_session_id();
    let in_flight = Arc::new(InFlight::default());
    let mut spoke = false;
    let result = serve_lines(stream, session, &id, &in_flight, &mut spoke);
    if spoke {
        finish(session, &id, &in_flight, end_wait);
    }
    result
}

/// Waits for the connection's calls (at most `end_wait`), then forgets it.
fn finish(session: &Session, id: &str, in_flight: &InFlight, end_wait: Duration) {
    if !in_flight.wait_idle(end_wait) {
        log::warn!(
            "MCP local connection ended with tool calls still running after {end_wait:?}; \
             reporting its end anyway"
        );
    }
    session.forget(id);
}

/// Counts the tool calls of one connection that are still being handled.
#[derive(Debug, Default)]
struct InFlight {
    count: Mutex<usize>,
    idle: Condvar,
}

impl InFlight {
    /// Counts a call until the returned guard is dropped.
    fn start(self: &Arc<Self>) -> CallGuard {
        *self.count.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        CallGuard(self.clone())
    }

    /// Waits until no call is in flight, at most `timeout`. False if calls
    /// were still running when the time was up.
    fn wait_idle(&self, timeout: Duration) -> bool {
        let count = self.count.lock().unwrap_or_else(|e| e.into_inner());
        let (count, _) = self
            .idle
            .wait_timeout_while(count, timeout, |n| *n > 0)
            .unwrap_or_else(|e| e.into_inner());
        *count == 0
    }
}

/// One call counted by [`InFlight`]. Dropping it ends the call, also when
/// the call's thread panics or cannot be started.
struct CallGuard(Arc<InFlight>);

impl Drop for CallGuard {
    fn drop(&mut self) {
        let mut count = self.0.count.lock().unwrap_or_else(|e| e.into_inner());
        *count -= 1;
        if *count == 0 {
            self.0.idle.notify_all();
        }
    }
}

/// Serves the connection's lines until it ends. `spoke` is set once a
/// line that is not blank arrives.
fn serve_lines(
    stream: Stream,
    session: &Arc<Session>,
    id: &str,
    in_flight: &Arc<InFlight>,
    spoke: &mut bool,
) -> io::Result<()> {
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
        *spoke = true;
        let message = match serde_json::from_str::<Value>(text) {
            Ok(message) => message,
            Err(_) => {
                if let Some(response) = session.handle_text_from(text, Some(id)) {
                    write_line(&writer, &response)?;
                }
                continue;
            }
        };
        if message["method"] == CLIENT_HELLO && message.get("id").is_none() {
            // Taken here, not by the session: only the stdio bridge sends it,
            // so HTTP clients cannot. A notification: nothing is written back.
            session.client_hello(id, message.get("params"));
            continue;
        }
        if message["method"] == OPEN_REQUEST
            && let Some(open) = session.open_requests()
        {
            let request_id = message.get("id").cloned().unwrap_or(Value::Null);
            let params = message.get("params").cloned().unwrap_or(Value::Null);
            let open = open.clone();
            let writer = writer.clone();
            thread::Builder::new()
                .name("mcp-local-open".into())
                .spawn(move || serve_open(open, request_id, params, &writer))?;
            continue;
        }
        let slow = message.is_array() || message["method"] == "tools/call";
        if slow {
            let session = session.clone();
            let writer = writer.clone();
            let id = id.to_owned();
            // Counted before the next line is read, so the end of the
            // connection always finds it.
            let call = in_flight.start();
            thread::Builder::new()
                .name("mcp-local-call".into())
                .spawn(move || {
                    let response = session.handle_value_from(message, Some(&id));
                    drop(call);
                    if let Some(response) = response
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

/// Passes an [`OPEN_REQUEST`] to the app, writes its answer, and once the
/// app drops the request (what it opened was closed) the [`OPEN_CLOSED`]
/// notification. Not counted as a call in flight: it lasts as long as the
/// comparison stays open.
fn serve_open(open: mpsc::Sender<OpenRequest>, id: Value, params: Value, writer: &Mutex<Stream>) {
    let (request, answers) = OpenRequest::new(params);
    let response = if open.send(request).is_err() {
        error_response_for(id, codes::SERVER_ERROR, "fastdiff is shutting down")
    } else {
        match answers.recv() {
            Ok(Ok(result)) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Ok(Err(message)) => error_response_for(id, codes::SERVER_ERROR, &message),
            Err(_) => error_response_for(id, codes::SERVER_ERROR, "fastdiff did not open it"),
        }
    };
    let failed = response.get("error").is_some();
    if write_line(writer, &response.to_string()).is_err() || failed {
        return;
    }
    // Later answers are ignored; the channel ends when the request is dropped.
    while answers.recv().is_ok() {}
    let closed = json!({"jsonrpc": "2.0", "method": OPEN_CLOSED});
    let _ = write_line(writer, &closed.to_string());
}

fn write_line(writer: &Mutex<Stream>, text: &str) -> io::Result<()> {
    let mut stream = writer.lock().unwrap();
    let mut buffer = Vec::with_capacity(text.len() + 1);
    buffer.extend_from_slice(text.as_bytes());
    buffer.push(b'\n');
    stream.write_all(&buffer)?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    // The connection tests need Unix sockets (Stream::pair); so do their helpers.
    #[cfg(unix)]
    use crate::{ServerInfo, Tool, ToolCall, ToolResult};

    /// Long enough never to run out in a test that expects the calls to finish.
    const PATIENT: Duration = Duration::from_secs(60);
    /// How long a test waits for something that must happen.
    #[cfg(unix)]
    const MUST: Duration = Duration::from_secs(10);

    #[cfg(unix)]
    fn session() -> (
        Arc<Session>,
        mpsc::Receiver<ToolCall>,
        mpsc::Receiver<String>,
    ) {
        let info = Arc::new(ServerInfo {
            name: "fastdiff".into(),
            title: None,
            version: "0".into(),
            instructions: String::new(),
            tools: vec![Tool {
                name: "set_status".into(),
                title: None,
                description: "Sets a status".into(),
                input_schema: json!({"type": "object"}),
                read_only: false,
            }],
            prompts: Vec::new(),
        });
        let (calls, call_rx) = mpsc::channel();
        let (ended, ended_rx) = mpsc::channel();
        (
            Arc::new(Session::new(info, calls).with_ended(ended)),
            call_rx,
            ended_rx,
        )
    }

    /// Serves a connection on which an agent initialized, made a tool call
    /// and closed its side, up to the end of input. Returns the agent's side
    /// and the connection's in-flight calls. The tool call is still waiting
    /// for the app then: nobody has received it yet.
    #[cfg(unix)]
    fn serve_until_closed(session: &Arc<Session>, id: &str) -> (Stream, Arc<InFlight>) {
        let (agent, server) = Stream::pair().unwrap();
        let lines = [
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                   "params": {"clientInfo": {"name": "agent", "version": "1"}}}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                   "params": {"name": "set_status", "arguments": {}}}),
        ];
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        (&agent).write_all(text.as_bytes()).unwrap();
        agent.shutdown(Shutdown::Write).unwrap();
        let in_flight = Arc::new(InFlight::default());
        let mut spoke = false;
        serve_lines(server, session, id, &in_flight, &mut spoke).unwrap();
        assert!(spoke);
        (agent, in_flight)
    }

    /// The lines the server wrote to the agent, in order.
    #[cfg(unix)]
    fn replies(agent: Stream) -> Vec<Value> {
        agent.set_read_timeout(Some(MUST)).unwrap();
        BufReader::new(agent)
            .lines()
            .map(|l| serde_json::from_str(&l.unwrap()).unwrap())
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn end_waits_for_calls_in_flight() {
        let (session, calls, ended) = session();
        let (agent, in_flight) = serve_until_closed(&session, "c1");

        // The connection is closed; its end waits for the call.
        let finishing = {
            let session = session.clone();
            let in_flight = in_flight.clone();
            thread::spawn(move || finish(&session, "c1", &in_flight, PATIENT))
        };
        let call = calls.recv_timeout(MUST).unwrap();
        assert_eq!(call.name, "set_status");
        assert_eq!(call.session.as_deref(), Some("c1"));
        // Not a timing assumption: with the call unanswered, the end must not
        // come at all. This only bounds how long the test looks for a bug.
        assert!(ended.recv_timeout(Duration::from_millis(200)).is_err());

        call.reply(ToolResult::Ok("done".into()));
        assert_eq!(ended.recv_timeout(MUST).as_deref(), Ok("c1"));
        finishing.join().unwrap();

        // The agent's side was closed for writing only: it got both answers.
        let mut replies = replies(agent);
        replies.sort_by_key(|r| r["id"].as_i64());
        assert_eq!(replies.len(), 2);
        assert_eq!(replies[1]["result"]["content"][0]["text"], "done");
    }

    #[cfg(unix)]
    #[test]
    fn end_is_reported_when_calls_take_too_long() {
        let (session, calls, ended) = session();
        let (_agent, in_flight) = serve_until_closed(&session, "c2");
        let call = calls.recv_timeout(MUST).unwrap();

        // The app does not answer: the end comes after the wait anyway.
        finish(&session, "c2", &in_flight, Duration::from_millis(20));
        assert_eq!(ended.try_recv().as_deref(), Ok("c2"));
        call.reply(ToolResult::Ok("late".into()));
    }

    #[cfg(unix)]
    #[test]
    fn serve_connection_reports_the_end_after_its_calls() {
        let (session, calls, ended) = session();
        let (agent, server) = Stream::pair().unwrap();
        let serving = {
            let session = session.clone();
            thread::spawn(move || serve_connection(server, &session, PATIENT))
        };
        let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                          "params": {"clientInfo": {"name": "agent", "version": "1"}}});
        let call = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                          "params": {"name": "set_status", "arguments": {}}});
        (&agent)
            .write_all(format!("{init}\n{call}\n").as_bytes())
            .unwrap();
        let call = calls.recv_timeout(MUST).unwrap();
        // Like the bridge on end of stdin: close both directions at once.
        agent.shutdown(Shutdown::Both).unwrap();
        assert!(ended.recv_timeout(Duration::from_millis(200)).is_err());
        let id = call.session.clone().unwrap();
        call.reply(ToolResult::Ok("done".into()));
        assert_eq!(ended.recv_timeout(MUST), Ok(id));
        // The answer could not be written any more; the connection still ends cleanly.
        let _ = serving.join().unwrap();
    }

    /// A bridge's connection: the hello first, then a tool call without
    /// `initialize`. The call carries the hello's cwd and pid, nothing is
    /// written back for the hello, and the unnamed connection's end is
    /// reported.
    #[cfg(unix)]
    #[test]
    fn hello_reaches_tool_calls_and_gets_no_reply() {
        let (session, calls, ended) = session();
        let (agent, server) = Stream::pair().unwrap();
        let serving = {
            let session = session.clone();
            thread::spawn(move || serve_connection(server, &session, PATIENT))
        };
        let cwd = std::env::current_dir().unwrap();
        let hello = json!({"jsonrpc": "2.0", "method": CLIENT_HELLO,
                           "params": {"cwd": cwd.to_str().unwrap(), "pid": 4242}});
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": "set_status", "arguments": {}}});
        (&agent)
            .write_all(format!("{hello}\n{call}\n").as_bytes())
            .unwrap();
        let call = calls.recv_timeout(MUST).unwrap();
        assert_eq!(call.client, None);
        assert_eq!(call.client_cwd.as_deref(), Some(cwd.as_path()));
        assert_eq!(call.client_pid, Some(4242));
        let id = call.session.clone().unwrap();
        call.reply(ToolResult::Ok("done".into()));
        agent.shutdown(Shutdown::Write).unwrap();
        assert_eq!(ended.recv_timeout(MUST), Ok(id));
        serving.join().unwrap().unwrap();

        // One line only: the call's answer. None for the hello.
        let replies = replies(agent);
        assert_eq!(replies.len(), 1, "{replies:?}");
        assert_eq!(replies[0]["id"], 1);
    }

    /// A bridge without a hello (older than it): the calls carry no cwd.
    #[cfg(unix)]
    #[test]
    fn no_hello_no_cwd() {
        let (session, calls, ended) = session();
        let (agent, in_flight) = serve_until_closed(&session, "c3");
        let call = calls.recv_timeout(MUST).unwrap();
        assert_eq!((call.client.as_deref(), call.client_cwd.as_deref(), call.client_pid), (Some("agent"), None, None));
        call.reply(ToolResult::Ok("done".into()));
        finish(&session, "c3", &in_flight, PATIENT);
        assert_eq!(ended.try_recv().as_deref(), Ok("c3"));
        assert_eq!(replies(agent).len(), 2);
    }

    /// A connection that sends no line is a probe: its end is not reported.
    /// One that sends anything, even without `initialize`, is.
    #[cfg(unix)]
    #[test]
    fn only_connections_that_spoke_report_their_end() {
        let (session, _calls, ended) = session();
        let (agent, server) = Stream::pair().unwrap();
        (&agent).write_all(b"\n  \n").unwrap();
        drop(agent);
        serve_connection(server, &session, PATIENT).unwrap();
        assert!(ended.try_recv().is_err(), "a probe");

        let (agent, server) = Stream::pair().unwrap();
        let ping = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
        (&agent).write_all(format!("{ping}\n").as_bytes()).unwrap();
        agent.shutdown(Shutdown::Write).unwrap();
        serve_connection(server, &session, PATIENT).unwrap();
        assert!(ended.try_recv().is_ok(), "an unnamed connection that spoke");
        assert_eq!(replies(agent).len(), 1);
    }

    /// What a second server does on finding the endpoint taken: its probe
    /// connection to the first server reports no end there.
    #[cfg(unix)]
    #[test]
    fn bind_probe_reports_no_end() {
        let dir = std::env::temp_dir().join(format!("fdmcp-probe-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let endpoint = LocalEndpoint::new(dir.join("mcp.sock"));
        let (session, _calls, ended) = session();
        let mut server = LocalServer::start(endpoint.clone(), session.clone()).unwrap();
        let (other, _other_calls, other_ended) = self::session();
        let err = LocalServer::start(endpoint.clone(), other).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
        // The probe's connection thread may still be running: give it the
        // time to report, which it must not.
        assert!(ended.recv_timeout(Duration::from_millis(300)).is_err());
        assert!(other_ended.try_recv().is_err());
        server.stop();
        let _ = fs::remove_dir_all(&dir);
    }

    /// A hand-over from the command line: answered when the app shows it,
    /// the close notified when the app drops the request. A session that
    /// does not take hand-overs answers like an older fastdiff.
    #[cfg(unix)]
    #[test]
    fn open_requests_reach_the_app() {
        let (session, _calls, _ended) = session();
        let (opens, open_rx) = mpsc::channel();
        let with_open = Arc::new((*session).clone().with_open(opens));
        let (agent, server) = Stream::pair().unwrap();
        let serving = thread::spawn(move || serve_connection(server, &with_open, PATIENT));
        let open = json!({"jsonrpc": "2.0", "id": 1, "method": OPEN_REQUEST, "params": {"paths": ["a", "b"]}});
        (&agent).write_all(format!("{open}\n").as_bytes()).unwrap();
        let request = open_rx.recv_timeout(MUST).unwrap();
        assert_eq!(request.params["paths"][0], "a");
        request.opened(Ok(json!({"shown": true})));
        agent.set_read_timeout(Some(MUST)).unwrap();
        let mut reader = BufReader::new(agent.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["result"]["shown"], true);
        drop(request);
        line.clear();
        reader.read_line(&mut line).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["method"], OPEN_CLOSED);
        agent.shutdown(Shutdown::Write).unwrap();
        serving.join().unwrap().unwrap();

        let (agent, server) = Stream::pair().unwrap();
        (&agent).write_all(format!("{open}\n").as_bytes()).unwrap();
        agent.shutdown(Shutdown::Write).unwrap();
        serve_connection(server, &session, PATIENT).unwrap();
        let r = replies(agent);
        assert_eq!(r[0]["error"]["code"], codes::METHOD_NOT_FOUND, "{r:?}");
    }

    /// Only a socket of this user counts: another user's, a file or a
    /// symlink to a socket do not, and binding leaves them alone.
    #[cfg(unix)]
    #[test]
    fn only_own_sockets() {
        let dir = std::env::temp_dir().join(format!("fdmcp-owner-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("own.sock");
        let _listener = Listener::bind(&socket).unwrap();
        let me = getuid();
        assert!(check_owner(&socket, me).is_ok());
        let foreign = check_owner(&socket, me.wrapping_add(1)).unwrap_err();
        assert_eq!(foreign.kind(), io::ErrorKind::PermissionDenied);
        assert!(foreign.to_string().contains("belongs to user"), "{foreign}");
        let file = dir.join("file.sock");
        fs::write(&file, "").unwrap();
        assert_eq!(check_owner(&file, me).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        let link = dir.join("link.sock");
        std::os::unix::fs::symlink(&socket, &link).unwrap();
        assert_eq!(check_owner(&link, me).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(check_owner(&dir.join("none.sock"), me).unwrap_err().kind(), io::ErrorKind::NotFound);
        // A file in the way: the server does not start and the file stays.
        let (session, _calls, _ended) = session();
        let err = LocalServer::start(LocalEndpoint::new(&file), session).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(file.is_file());
        assert!(LocalEndpoint::new(&link).connect().is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn in_flight_counts_guards() {
        let in_flight = Arc::new(InFlight::default());
        assert!(in_flight.wait_idle(Duration::ZERO));
        let a = in_flight.start();
        let b = in_flight.start();
        drop(a);
        assert!(!in_flight.wait_idle(Duration::from_millis(1)));
        let waiter = {
            let in_flight = in_flight.clone();
            thread::spawn(move || in_flight.wait_idle(PATIENT))
        };
        drop(b);
        assert!(waiter.join().unwrap());
    }
}
