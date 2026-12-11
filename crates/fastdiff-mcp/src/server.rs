//! Starting and stopping a transport.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::mpsc::Sender;

use crate::http::HttpServer;
use crate::local::{LocalEndpoint, LocalServer};
use crate::session::Session;
use crate::{ServerInfo, ToolCall};

/// How clients reach the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transport {
    /// Streamable HTTP on this address, path `/mcp` (or `/`). Port 0 picks a
    /// free port; [`ServerHandle::local_addr`] tells which.
    Http(SocketAddr),
    /// The local endpoint for the stdio bridge (`fastdiff --mcp`).
    Local(LocalEndpoint),
}

enum Running {
    Http(HttpServer),
    Local(LocalServer),
}

/// A running server. [`ServerHandle::stop`] or dropping it stops the
/// listener, so keep it alive as long as the server should run.
pub struct ServerHandle {
    running: Running,
}

impl ServerHandle {
    /// The bound TCP address: for [`Transport::Http`] always (with the real
    /// port if port 0 was asked), for [`Transport::Local`] only on Windows
    /// (the loopback listener). `None` for a Unix domain socket.
    pub fn local_addr(&self) -> Option<SocketAddr> {
        match &self.running {
            Running::Http(server) => Some(server.local_addr()),
            Running::Local(server) => server.local_addr(),
        }
    }

    /// How many local connections are open: bridges of agents, hand-overs
    /// from the command line, and for a moment the probes of other
    /// fastdiffs. Always 0 for HTTP, whose sessions have no connection.
    pub fn connections(&self) -> usize {
        match &self.running {
            Running::Http(_) => 0,
            Running::Local(server) => server.connections(),
        }
    }

    /// Stops the server. It accepts no new connections, local connections
    /// are closed, and the socket or port file is removed. Tool calls that
    /// are still waiting for the app finish on their own threads.
    pub fn stop(self) {
        // Drop does the work.
    }

    fn shutdown(&mut self) {
        match &mut self.running {
            Running::Http(server) => server.stop(),
            Running::Local(server) => server.stop(),
        }
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl std::fmt::Debug for ServerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self.running {
            Running::Http(_) => "Http",
            Running::Local(_) => "Local",
        };
        f.debug_struct("ServerHandle")
            .field("transport", &kind)
            .field("local_addr", &self.local_addr())
            .finish()
    }
}

/// Starts a server on `transport` and returns once it listens.
///
/// Every `tools/call` is sent to `calls` as a [`ToolCall`], from a server
/// thread. The client waits until the app calls [`ToolCall::reply`] (at
/// most 120 s). Binding errors (address in use, another fastdiff already on
/// the local endpoint) are returned here.
pub fn serve(
    info: Arc<ServerInfo>,
    transport: Transport,
    calls: Sender<ToolCall>,
) -> io::Result<ServerHandle> {
    serve_session(Session::new(info, calls), transport)
}

/// Like [`serve`], with a [`Session`] set up by the caller (for example
/// with [`Session::with_ended`]).
pub fn serve_session(session: Session, transport: Transport) -> io::Result<ServerHandle> {
    let session = Arc::new(session);
    let running = match transport {
        Transport::Http(addr) => Running::Http(HttpServer::start(addr, session)?),
        Transport::Local(endpoint) => Running::Local(LocalServer::start(endpoint, session)?),
    };
    Ok(ServerHandle { running })
}
