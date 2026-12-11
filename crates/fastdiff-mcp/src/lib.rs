//! A small MCP (Model Context Protocol) server for fastdiff.
//!
//! The crate speaks JSON-RPC 2.0 by hand with `serde_json`. It knows nothing
//! about the GUI: the app describes its tools and prompts in a [`ServerInfo`],
//! starts a transport with [`serve`] and answers every [`ToolCall`] that
//! arrives on the channel it passed in.
//!
//! There are two transports:
//!
//! - [`Transport::Http`]: the "Streamable HTTP" transport on `/mcp`, without
//!   an SSE stream and without authentication. Bind it to a local address.
//! - [`Transport::Local`]: newline-delimited JSON-RPC on a Unix domain socket
//!   (on Windows: loopback TCP, with the port written to a file). An MCP
//!   client does not talk to it directly. It starts `fastdiff --mcp`, which
//!   runs [`bridge_stdio`] and copies stdin and stdout to that endpoint.
//!
//! Everything is blocking and uses plain threads. There is no async runtime.

mod bridge;
mod http;
mod local;
mod server;
pub mod session;

use std::fmt;
use std::path::PathBuf;
use std::sync::mpsc::{self, Sender};

use serde_json::{Map, Value};

pub use bridge::{Opened, bridge_stdio, hand_over};
pub use local::{ENDPOINT_ENV, LocalEndpoint, default_local_endpoint};
pub use server::{ServerHandle, Transport, serve, serve_session};
pub use session::{OPEN_CLOSED, OPEN_REQUEST};
pub use session::Session;

/// Everything the server tells a client about itself.
#[derive(Debug)]
pub struct ServerInfo {
    /// Program name, returned as `serverInfo.name`.
    pub name: String,
    /// Display name, returned as `serverInfo.title` when set.
    pub title: Option<String>,
    /// Program version, returned as `serverInfo.version`.
    pub version: String,
    /// Returned as `instructions` in the initialize result.
    pub instructions: String,
    /// The tools offered by `tools/list` and `tools/call`.
    pub tools: Vec<Tool>,
    /// The prompts offered by `prompts/list` and `prompts/get`.
    pub prompts: Vec<Prompt>,
}

/// A tool the client can call.
#[derive(Debug, Clone)]
pub struct Tool {
    /// Unique name the client uses in `tools/call`.
    pub name: String,
    /// Display name.
    pub title: Option<String>,
    /// What the tool does. Clients show this to the model.
    pub description: String,
    /// JSON Schema of the `arguments` object.
    pub input_schema: Value,
    /// Sent as `annotations.readOnlyHint`. True if the tool changes nothing.
    pub read_only: bool,
}

/// Builds the text of a prompt from the client's arguments.
pub type PromptRenderer = Box<dyn Fn(&Map<String, Value>) -> String + Send + Sync>;

/// A prompt template the client can fetch.
pub struct Prompt {
    /// Unique name the client uses in `prompts/get`.
    pub name: String,
    /// Display name.
    pub title: Option<String>,
    /// What the prompt is for.
    pub description: String,
    /// The arguments the client may or must fill in.
    pub arguments: Vec<PromptArgument>,
    /// Builds the text of the prompt from the client's arguments.
    /// Required arguments are checked before this is called.
    pub render: PromptRenderer,
}

impl fmt::Debug for Prompt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Prompt")
            .field("name", &self.name)
            .field("title", &self.title)
            .field("description", &self.description)
            .field("arguments", &self.arguments)
            .finish_non_exhaustive()
    }
}

/// One argument of a [`Prompt`].
#[derive(Debug, Clone)]
pub struct PromptArgument {
    /// Argument name.
    pub name: String,
    /// What the argument means.
    pub description: String,
    /// If true, `prompts/get` without this argument is an error.
    pub required: bool,
}

/// A `tools/call` the app must answer.
///
/// It arrives on the channel given to [`serve`], on a server thread. The app
/// can forward it to its UI thread and answer there. The client waits until
/// [`ToolCall::reply`] is called, at most 120 seconds. Dropping the call
/// without a reply answers it at once with a tool error.
#[derive(Debug)]
pub struct ToolCall {
    /// Name of the tool. It is always one of [`ServerInfo::tools`].
    pub name: String,
    /// The `arguments` object from the client (an empty object if missing).
    pub arguments: Value,
    /// The client's `clientInfo.name` from `initialize`, if known.
    pub client: Option<String>,
    /// The connection (stdio) or HTTP session the call came from.
    pub session: Option<String>,
    /// The working directory of the `fastdiff --mcp` bridge the call came
    /// through, from the hello it sends on connecting. `None` for HTTP, for
    /// bridges older than the hello and for calls without a connection. Not
    /// to be confused with a tool's own `cwd` argument.
    pub client_cwd: Option<PathBuf>,
    /// The process id of that bridge, from the same hello.
    pub client_pid: Option<u32>,
    reply: Sender<ToolResult>,
}

impl ToolCall {
    /// Sends the result back to the waiting client.
    pub fn reply(self, result: ToolResult) {
        // The receiver is gone if the call timed out. Nothing to do then.
        let _ = self.reply.send(result);
    }
}

/// The answer to a [`ToolCall`].
#[derive(Debug, Clone)]
pub enum ToolResult {
    /// Success, returned as one text content block.
    Ok(String),
    /// Success with data. Returned as a text block with pretty-printed JSON.
    /// If the value is an object it is also returned as `structuredContent`
    /// (MCP requires that to be an object).
    Json(Value),
    /// Failure, returned as a text block with `isError: true`. The model sees
    /// the message and can react to it.
    Err(String),
}

/// A comparison handed over from the command line ([`hand_over`]): a
/// `fastdiff a b` asks the running fastdiff to show it instead of opening a
/// window of its own.
///
/// It arrives on the channel given to [`Session::with_open`]. The app calls
/// [`OpenRequest::opened`] once it shows the comparison (or could not), and
/// keeps the request while the comparison is open: dropping it tells the
/// command line that it was closed, and that command ends then, as it would
/// have when closing its own window (`git difftool` relies on that).
#[derive(Debug)]
pub struct OpenRequest {
    /// The `params` of the request: what [`hand_over`] was given.
    pub params: Value,
    reply: mpsc::Sender<Result<Value, String>>,
}

impl OpenRequest {
    pub(crate) fn new(params: Value) -> (Self, mpsc::Receiver<Result<Value, String>>) {
        let (reply, rx) = mpsc::channel();
        (OpenRequest { params, reply }, rx)
    }

    /// Answers the request: `Ok` when the comparison is shown, `Err` with a
    /// message if not. Only the first answer counts.
    pub fn opened(&self, result: Result<Value, String>) {
        let _ = self.reply.send(result);
    }
}
