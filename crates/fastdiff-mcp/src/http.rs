//! The "Streamable HTTP" transport, without an SSE stream.
//!
//! POST carries JSON-RPC messages and gets the response as
//! `application/json`. GET and DELETE answer 405, which the MCP spec allows
//! for servers that offer no stream and no session termination. There is no
//! authentication: bind the server to a local address.

use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::{self, Read};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use tiny_http::{Header, Method, Request, Response, Server};

use crate::session::Session;

/// Requests with a larger body are refused with 413.
pub(crate) const MAX_BODY: usize = 8 * 1024 * 1024;

const SESSION_HEADER: &str = "Mcp-Session-Id";

/// A running HTTP listener.
pub(crate) struct HttpServer {
    server: Option<Arc<Server>>,
    addr: SocketAddr,
    stopping: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl HttpServer {
    /// Binds `addr` and starts the request thread.
    pub(crate) fn start(addr: SocketAddr, session: Arc<Session>) -> io::Result<Self> {
        let server = Arc::new(Server::http(addr).map_err(io::Error::other)?);
        let addr = server
            .server_addr()
            .to_ip()
            .ok_or_else(|| io::Error::other("HTTP server has no IP address"))?;
        let stopping = Arc::new(AtomicBool::new(false));
        let thread = {
            let server = server.clone();
            let stopping = stopping.clone();
            thread::Builder::new()
                .name("mcp-http".into())
                .spawn(move || receive_loop(&server, &session, &stopping))?
        };
        log::info!("MCP HTTP server listening on http://{addr}/mcp");
        Ok(HttpServer {
            server: Some(server),
            addr,
            stopping,
            thread: Some(thread),
        })
    }

    /// The address the server is bound to (with the real port if 0 was asked).
    pub(crate) fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Stops the request thread and closes the listening socket.
    pub(crate) fn stop(&mut self) {
        let Some(server) = self.server.take() else {
            return;
        };
        self.stopping.store(true, Ordering::SeqCst);
        server.unblock();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        // Dropping the last reference closes the listening socket.
        drop(server);
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn receive_loop(server: &Server, session: &Arc<Session>, stopping: &AtomicBool) {
    loop {
        match server.recv() {
            Ok(request) => {
                let session = session.clone();
                let spawned = thread::Builder::new()
                    .name("mcp-http-request".into())
                    .spawn(move || handle_request(request, &session));
                if let Err(e) = spawned {
                    log::warn!("MCP HTTP request thread: {e}");
                }
            }
            Err(_) if stopping.load(Ordering::SeqCst) => return,
            Err(e) => log::warn!("MCP HTTP receive failed: {e}"),
        }
    }
}

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("valid header")
}

fn request_header<'a>(request: &'a Request, name: &'static str) -> Option<&'a str> {
    request
        .headers()
        .iter()
        .find(|h| h.field.equiv(name))
        .map(|h| h.value.as_str())
}

/// True if an `Origin` header value names this machine.
pub(crate) fn is_local_origin(origin: &str) -> bool {
    let rest = origin.split_once("://").map_or(origin, |(_, rest)| rest);
    let authority = rest.split('/').next().unwrap_or("");
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = if authority.starts_with('[') {
        authority
            .split_once(']')
            .map_or(authority, |(h, _)| &h[1..])
    } else {
        authority.split(':').next().unwrap_or("")
    };
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
}

fn new_session_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut id = String::with_capacity(32);
    for _ in 0..2 {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        hasher.write_u128(nanos);
        hasher.write_u32(std::process::id());
        id.push_str(&format!("{:016x}", hasher.finish()));
    }
    id
}

fn contains_initialize(message: &Value) -> bool {
    match message {
        Value::Array(batch) => batch.iter().any(contains_initialize),
        message => message["method"] == "initialize",
    }
}

fn handle_request(mut request: Request, session: &Session) {
    let path = request.url().split('?').next().unwrap_or("");
    let path_ok = path == "/mcp" || path == "/" || path == "/mcp/";
    let origin = request_header(&request, "Origin").map(str::to_owned);
    let session_id = request_header(&request, SESSION_HEADER).map(str::to_owned);

    // Headers every answer gets: CORS for local browser clients, and the
    // session id the client sent us.
    let mut common = Vec::new();
    if let Some(origin) = &origin {
        if !is_local_origin(origin) {
            log::warn!("MCP HTTP: refused request from origin {origin}");
            respond(request, Response::empty(403), &[]);
            return;
        }
        common.push(header("Access-Control-Allow-Origin", origin));
        common.push(header("Vary", "Origin"));
        common.push(header("Access-Control-Expose-Headers", SESSION_HEADER));
    }

    if !path_ok {
        respond(request, Response::empty(404), &common);
        return;
    }

    match request.method() {
        Method::Options => {
            common.push(header(
                "Access-Control-Allow-Methods",
                "POST, GET, DELETE, OPTIONS",
            ));
            common.push(header(
                "Access-Control-Allow-Headers",
                "Content-Type, Accept, Authorization, Mcp-Session-Id, Mcp-Protocol-Version, Last-Event-ID",
            ));
            respond(request, Response::empty(204), &common);
        }
        Method::Post => {
            if request.body_length().is_some_and(|n| n > MAX_BODY) {
                respond(request, Response::empty(413), &common);
                return;
            }
            let mut body = Vec::new();
            let read = request
                .as_reader()
                .take(MAX_BODY as u64 + 1)
                .read_to_end(&mut body);
            if let Err(e) = read {
                log::debug!("MCP HTTP: reading the body failed: {e}");
                respond(request, Response::empty(400), &common);
                return;
            }
            if body.len() > MAX_BODY {
                respond(request, Response::empty(413), &common);
                return;
            }
            let text = String::from_utf8_lossy(&body);
            let reply = match serde_json::from_str::<Value>(&text) {
                Ok(message) => {
                    if contains_initialize(&message) {
                        common.push(header(SESSION_HEADER, &new_session_id()));
                    } else if let Some(id) = &session_id {
                        common.push(header(SESSION_HEADER, id));
                    }
                    session.handle_value(message).map(|r| r.to_string())
                }
                // Gives the JSON-RPC parse error.
                Err(_) => session.handle_text(&text),
            };
            match reply {
                Some(json) => {
                    common.push(header("Content-Type", "application/json"));
                    respond(request, Response::from_string(json), &common);
                }
                None => respond(request, Response::empty(202), &common),
            }
        }
        _ => {
            common.push(header("Allow", "POST, OPTIONS"));
            respond(request, Response::empty(405), &common);
        }
    }
}

fn respond<R: Read>(request: Request, response: Response<R>, headers: &[Header]) {
    let response = headers
        .iter()
        .cloned()
        .fold(response, |r, h| r.with_header(h));
    if let Err(e) = request.respond(response) {
        log::debug!("MCP HTTP: sending the response failed: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_origins() {
        for origin in [
            "http://localhost",
            "http://localhost:6274",
            "https://LOCALHOST:1/x",
            "http://127.0.0.1:8080",
            "http://[::1]:3000",
            "http://[::1]",
        ] {
            assert!(is_local_origin(origin), "{origin}");
        }
        for origin in [
            "null",
            "http://example.com",
            "http://localhost.evil.com",
            "http://127.0.0.1.nip.io",
            "http://[::2]:80",
            "http://localhost@evil.com",
        ] {
            assert!(!is_local_origin(origin), "{origin}");
        }
    }

    #[test]
    fn session_ids_differ() {
        let a = new_session_id();
        assert_eq!(a.len(), 32);
        assert_ne!(a, new_session_id());
    }
}
