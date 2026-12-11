//! The MCP protocol itself: JSON-RPC 2.0 messages in, responses out.
//!
//! Both transports use one [`Session`]. It serves many connections at once.
//! Per client it keeps the `clientInfo` name and, for stdio connections, the
//! bridge's working directory and process id from its hello
//! ([`CLIENT_HELLO`]), by the id the transport gives the connection (stdio)
//! or HTTP session, so tool calls can say who made them.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::{OpenRequest, Prompt, ServerInfo, Tool, ToolCall, ToolResult};

/// The protocol versions this server speaks, newest first.
pub const PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

/// The notification `fastdiff --mcp` sends first on every connection, before
/// any line from its client: `{"cwd": "/abs/path", "pid": 1234}` in `params`,
/// either of them may be missing. It is a notification, so no reply is
/// written, and a GUI that does not know it ignores it like any other.
pub const CLIENT_HELLO: &str = "notifications/fastdiff/client";

/// The request a `fastdiff a b` on the command line sends to the running
/// fastdiff instead of opening a window of its own (see [`OpenRequest`]).
/// Only the local endpoint takes it.
pub const OPEN_REQUEST: &str = "fastdiff/open";

/// The notification that follows the answer to an [`OPEN_REQUEST`] once
/// what it opened is closed again.
pub const OPEN_CLOSED: &str = "notifications/fastdiff/closed";

/// How long a `tools/call` waits for the app by default.
pub const DEFAULT_TOOL_TIMEOUT: Duration = Duration::from_secs(120);

/// JSON-RPC error codes.
pub mod codes {
    /// The message is not valid JSON.
    pub const PARSE_ERROR: i64 = -32700;
    /// The message is not a valid request.
    pub const INVALID_REQUEST: i64 = -32600;
    /// The method does not exist.
    pub const METHOD_NOT_FOUND: i64 = -32601;
    /// The parameters are wrong, e.g. an unknown tool or a missing argument.
    pub const INVALID_PARAMS: i64 = -32602;
    /// Generic server error (used by the stdio bridge without a GUI).
    pub const SERVER_ERROR: i64 = -32000;
}

/// Answers MCP messages for one [`ServerInfo`].
///
/// `tools/call` blocks the calling thread until the app replies, so call
/// [`Session::handle_text`] from a thread that may block.
#[derive(Debug, Clone)]
pub struct Session {
    info: Arc<ServerInfo>,
    calls: Sender<ToolCall>,
    tool_timeout: Duration,
    /// What is known about the client, by connection or HTTP session id.
    clients: Arc<Mutex<HashMap<String, Client>>>,
    /// Told the id of every connection that ends (see [`Session::with_ended`]).
    ended: Option<Sender<String>>,
    /// Gets the [`OPEN_REQUEST`]s (see [`Session::with_open`]).
    open: Option<Sender<OpenRequest>>,
}

/// What a connection or HTTP session told about its client.
#[derive(Debug, Default, Clone)]
struct Client {
    /// `clientInfo.name` from `initialize`.
    name: Option<String>,
    /// The bridge's working directory from [`CLIENT_HELLO`].
    cwd: Option<PathBuf>,
    /// The bridge's process id from [`CLIENT_HELLO`].
    pid: Option<u32>,
    /// True once the connection sent its [`CLIENT_HELLO`].
    hello: bool,
}

/// A JSON-RPC error.
struct RpcError {
    code: i64,
    message: String,
}

impl RpcError {
    fn new(code: i64, message: impl Into<String>) -> Self {
        RpcError {
            code,
            message: message.into(),
        }
    }
}

impl Session {
    /// Creates a session. Tool calls are sent to `calls`.
    pub fn new(info: Arc<ServerInfo>, calls: Sender<ToolCall>) -> Self {
        Session {
            info,
            calls,
            tool_timeout: DEFAULT_TOOL_TIMEOUT,
            clients: Arc::default(),
            ended: None,
            open: None,
        }
    }

    /// Sends the id of every connection that ends to `ended`: the same id
    /// as [`ToolCall::session`] of its calls. Every stdio connection that
    /// sent at least one line counts, also one that never named its client
    /// or made a call, so the app must cope with ids it has not seen. A
    /// connection that ends without a word is not reported: that is a probe,
    /// such as a second fastdiff checking whether the endpoint is taken. HTTP
    /// sessions have no end the server sees.
    ///
    /// A connection's id is sent only after the tool calls it started were
    /// answered or gave up (at most a few seconds later), so an app that
    /// handles both channels sees a connection's calls before its end.
    pub fn with_ended(mut self, ended: Sender<String>) -> Self {
        self.ended = Some(ended);
        self
    }

    /// Sends every [`OPEN_REQUEST`] of the local endpoint to `open`. Without
    /// it, the request gets a "method not found" error, as from a fastdiff
    /// older than it.
    pub fn with_open(mut self, open: Sender<OpenRequest>) -> Self {
        self.open = Some(open);
        self
    }

    /// Where [`OPEN_REQUEST`]s go, if the app takes them.
    pub(crate) fn open_requests(&self) -> Option<&Sender<OpenRequest>> {
        self.open.as_ref()
    }

    /// Sets how long a `tools/call` waits for the app (default 120 s).
    pub fn with_tool_timeout(mut self, timeout: Duration) -> Self {
        self.tool_timeout = timeout;
        self
    }

    /// The server description this session answers for.
    pub fn info(&self) -> &ServerInfo {
        &self.info
    }

    /// Handles one message as text: a request, a notification, a response
    /// or a batch (JSON array). Returns the response text, or `None` if
    /// nothing must be sent back. Invalid JSON gives a parse error.
    pub fn handle_text(&self, text: &str) -> Option<String> {
        self.handle_text_from(text, None)
    }

    /// Like [`Session::handle_text`], for the connection or HTTP session `from`.
    pub fn handle_text_from(&self, text: &str, from: Option<&str>) -> Option<String> {
        let response = match serde_json::from_str::<Value>(text) {
            Ok(message) => self.handle_value_from(message, from)?,
            Err(e) => error_response(
                Value::Null,
                RpcError::new(codes::PARSE_ERROR, format!("parse error: {e}")),
            ),
        };
        Some(response.to_string())
    }

    /// Handles one parsed message or batch. Returns the response (an array
    /// for a batch), or `None` if nothing must be sent back.
    pub fn handle_value(&self, message: Value) -> Option<Value> {
        self.handle_value_from(message, None)
    }

    /// Like [`Session::handle_value`], for the connection or HTTP session `from`: `initialize`
    /// remembers the client's name for it, and tool calls carry both.
    pub fn handle_value_from(&self, message: Value, from: Option<&str>) -> Option<Value> {
        match message {
            Value::Array(batch) if batch.is_empty() => Some(error_response(
                Value::Null,
                RpcError::new(codes::INVALID_REQUEST, "empty batch"),
            )),
            Value::Array(batch) => {
                let responses: Vec<Value> = batch
                    .into_iter()
                    .filter_map(|m| self.handle_one(m, from))
                    .collect();
                (!responses.is_empty()).then_some(Value::Array(responses))
            }
            message => self.handle_one(message, from),
        }
    }

    fn handle_one(&self, message: Value, from: Option<&str>) -> Option<Value> {
        let Value::Object(mut object) = message else {
            return Some(error_response(
                Value::Null,
                RpcError::new(codes::INVALID_REQUEST, "a message must be a JSON object"),
            ));
        };
        let id = object.remove("id");
        let Some(method) = object.get("method").and_then(Value::as_str) else {
            if object.contains_key("result") || object.contains_key("error") {
                // A response from the client. We never send requests, so ignore it.
                return None;
            }
            return Some(error_response(
                id.unwrap_or(Value::Null),
                RpcError::new(codes::INVALID_REQUEST, "missing method"),
            ));
        };
        let Some(id) = id else {
            // Notifications (initialized, cancelled, ...) need no answer.
            log::debug!("MCP notification {method}");
            return None;
        };
        let params = match object.get("params") {
            Some(Value::Object(params)) => params.clone(),
            None | Some(Value::Null) => Map::new(),
            Some(_) => {
                return Some(error_response(
                    id,
                    RpcError::new(codes::INVALID_PARAMS, "params must be an object"),
                ));
            }
        };
        log::debug!("MCP request {method}");
        Some(match self.dispatch(method, &params, from) {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(error) => error_response(id, error),
        })
    }

    fn dispatch(&self, method: &str, params: &Map<String, Value>, from: Option<&str>) -> Result<Value, RpcError> {
        match method {
            "initialize" => Ok(self.initialize(params, from)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({
                "tools": self.info.tools.iter().map(tool_json).collect::<Vec<_>>(),
            })),
            "tools/call" => self.call_tool(params, from),
            "prompts/list" => Ok(json!({
                "prompts": self.info.prompts.iter().map(prompt_json).collect::<Vec<_>>(),
            })),
            "prompts/get" => self.get_prompt(params),
            "resources/list" => Ok(json!({"resources": []})),
            "resources/templates/list" => Ok(json!({"resourceTemplates": []})),
            _ => Err(RpcError::new(
                codes::METHOD_NOT_FOUND,
                format!("method not found: {method}"),
            )),
        }
    }

    /// Forget what is kept for a connection or HTTP session that ended, and
    /// report its end (see [`Session::with_ended`]).
    pub fn forget(&self, from: &str) {
        self.lock_clients().remove(from);
        if let Some(ended) = &self.ended {
            // Nobody listens any more if the app is gone. Nothing to do then.
            let _ = ended.send(from.to_owned());
        }
    }

    /// Takes the [`CLIENT_HELLO`] of the connection `from`: its `params`.
    /// Only the first hello of a connection counts, so a client cannot
    /// replace what its bridge sent. A `cwd` that is not an absolute path
    /// and a `pid` that is not a number are left out.
    pub(crate) fn client_hello(&self, from: &str, params: Option<&Value>) {
        let mut clients = self.lock_clients();
        let client = clients.entry(from.to_owned()).or_default();
        if client.hello {
            log::debug!("MCP: a second client hello on one connection, ignored");
            return;
        }
        client.hello = true;
        let params = params.unwrap_or(&Value::Null);
        client.cwd = params
            .get("cwd")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute());
        client.pid = params
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|p| u32::try_from(p).ok());
    }

    fn lock_clients(&self) -> std::sync::MutexGuard<'_, HashMap<String, Client>> {
        self.clients.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn initialize(&self, params: &Map<String, Value>, from: Option<&str>) -> Value {
        if let (Some(from), Some(name)) = (from, params.get("clientInfo").and_then(|c| c.get("name")).and_then(Value::as_str)) {
            self.lock_clients().entry(from.to_owned()).or_default().name = Some(name.to_owned());
        }
        let requested = params.get("protocolVersion").and_then(Value::as_str);
        let version = requested
            .filter(|v| PROTOCOL_VERSIONS.contains(v))
            .unwrap_or(PROTOCOL_VERSIONS[0]);
        let mut server_info = json!({
            "name": self.info.name,
            "version": self.info.version,
        });
        if let Some(title) = &self.info.title {
            server_info["title"] = json!(title);
        }
        json!({
            "protocolVersion": version,
            "capabilities": {
                "tools": {"listChanged": false},
                "prompts": {"listChanged": false},
            },
            "serverInfo": server_info,
            "instructions": self.info.instructions,
        })
    }

    fn call_tool(&self, params: &Map<String, Value>, from: Option<&str>) -> Result<Value, RpcError> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::new(codes::INVALID_PARAMS, "missing tool name"))?;
        if !self.info.tools.iter().any(|t| t.name == name) {
            return Err(RpcError::new(
                codes::INVALID_PARAMS,
                format!("unknown tool: {name}"),
            ));
        }
        let arguments = match params.get("arguments") {
            None | Some(Value::Null) => Value::Object(Map::new()),
            Some(arguments @ Value::Object(_)) => arguments.clone(),
            Some(_) => {
                return Err(RpcError::new(
                    codes::INVALID_PARAMS,
                    "tool arguments must be an object",
                ));
            }
        };
        let (reply, answer) = mpsc::channel();
        let client = from.and_then(|f| self.lock_clients().get(f).cloned()).unwrap_or_default();
        let call = ToolCall {
            name: name.to_owned(),
            arguments,
            client: client.name,
            session: from.map(str::to_owned),
            client_cwd: client.cwd,
            client_pid: client.pid,
            reply,
        };
        let no_answer = || ToolResult::Err(format!("{} did not answer", self.info.name));
        let result = if self.calls.send(call).is_err() {
            log::warn!("MCP tool call {name}: the app no longer takes calls");
            no_answer()
        } else {
            match answer.recv_timeout(self.tool_timeout) {
                Ok(result) => result,
                Err(RecvTimeoutError::Timeout) => {
                    log::warn!(
                        "MCP tool call {name}: no answer within {:?}",
                        self.tool_timeout
                    );
                    no_answer()
                }
                Err(RecvTimeoutError::Disconnected) => {
                    log::warn!("MCP tool call {name}: dropped without an answer");
                    no_answer()
                }
            }
        };
        Ok(tool_result_json(result))
    }

    fn get_prompt(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::new(codes::INVALID_PARAMS, "missing prompt name"))?;
        let prompt = self
            .info
            .prompts
            .iter()
            .find(|p| p.name == name)
            .ok_or_else(|| {
                RpcError::new(codes::INVALID_PARAMS, format!("unknown prompt: {name}"))
            })?;
        let arguments = match params.get("arguments") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(arguments)) => arguments.clone(),
            Some(_) => {
                return Err(RpcError::new(
                    codes::INVALID_PARAMS,
                    "prompt arguments must be an object",
                ));
            }
        };
        if let Some(missing) = prompt
            .arguments
            .iter()
            .find(|a| a.required && arguments.get(&a.name).is_none_or(Value::is_null))
        {
            return Err(RpcError::new(
                codes::INVALID_PARAMS,
                format!(
                    "missing required argument '{}' for prompt '{name}'",
                    missing.name
                ),
            ));
        }
        let text = (prompt.render)(&arguments);
        Ok(json!({
            "description": prompt.description,
            "messages": [{
                "role": "user",
                "content": {"type": "text", "text": text},
            }],
        }))
    }
}

/// Builds a JSON-RPC error response.
fn error_response(id: Value, error: RpcError) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": error.code, "message": error.message},
    })
}

/// Builds a JSON-RPC error response with a code and message. Used by the
/// stdio bridge when no GUI is running.
pub(crate) fn error_response_for(id: Value, code: i64, message: &str) -> Value {
    error_response(id, RpcError::new(code, message))
}

fn tool_json(tool: &Tool) -> Value {
    let mut value = json!({
        "name": tool.name,
        "description": tool.description,
        "inputSchema": tool.input_schema,
        "annotations": {"readOnlyHint": tool.read_only},
    });
    if let Some(title) = &tool.title {
        value["title"] = json!(title);
    }
    value
}

fn prompt_json(prompt: &Prompt) -> Value {
    let arguments: Vec<Value> = prompt
        .arguments
        .iter()
        .map(|a| {
            json!({
                "name": a.name,
                "description": a.description,
                "required": a.required,
            })
        })
        .collect();
    let mut value = json!({
        "name": prompt.name,
        "description": prompt.description,
        "arguments": arguments,
    });
    if let Some(title) = &prompt.title {
        value["title"] = json!(title);
    }
    value
}

fn tool_result_json(result: ToolResult) -> Value {
    let text_block = |text: String| json!([{"type": "text", "text": text}]);
    match result {
        ToolResult::Ok(text) => json!({"content": text_block(text)}),
        ToolResult::Err(text) => json!({"content": text_block(text), "isError": true}),
        ToolResult::Json(value) => {
            let text = serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
            let mut result = json!({"content": text_block(text)});
            if value.is_object() {
                result["structuredContent"] = value;
            }
            result
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PromptArgument;
    use std::thread;

    fn info() -> Arc<ServerInfo> {
        Arc::new(ServerInfo {
            name: "fastdiff".into(),
            title: Some("fastdiff".into()),
            version: "1.2.3".into(),
            instructions: "Use the tools.".into(),
            tools: vec![
                Tool {
                    name: "echo".into(),
                    title: Some("Echo".into()),
                    description: "Echoes its input".into(),
                    input_schema: json!({"type": "object", "properties": {"text": {"type": "string"}}}),
                    read_only: true,
                },
                Tool {
                    name: "state".into(),
                    title: None,
                    description: "Returns JSON".into(),
                    input_schema: json!({"type": "object"}),
                    read_only: false,
                },
            ],
            prompts: vec![Prompt {
                name: "review".into(),
                title: None,
                description: "Review a file".into(),
                arguments: vec![
                    PromptArgument {
                        name: "file".into(),
                        description: "The file".into(),
                        required: true,
                    },
                    PromptArgument {
                        name: "focus".into(),
                        description: "What to look at".into(),
                        required: false,
                    },
                ],
                render: Box::new(|args| {
                    format!(
                        "Review {} ({})",
                        args["file"].as_str().unwrap_or(""),
                        args.get("focus").and_then(Value::as_str).unwrap_or("all")
                    )
                }),
            }],
        })
    }

    /// A session whose tool calls are never answered (the receiver is dropped).
    fn session() -> Session {
        let (tx, _rx) = mpsc::channel();
        Session::new(info(), tx)
    }

    fn call(session: &Session, message: Value) -> Value {
        let text = session
            .handle_text(&message.to_string())
            .expect("a response");
        serde_json::from_str(&text).unwrap()
    }

    #[test]
    fn initialize_negotiates_the_version() {
        let s = session();
        let r = call(
            &s,
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                   "params": {"protocolVersion": "2025-03-26", "capabilities": {},
                              "clientInfo": {"name": "t", "version": "0"}}}),
        );
        assert_eq!(
            r,
            json!({"jsonrpc": "2.0", "id": 1, "result": {
                "protocolVersion": "2025-03-26",
                "capabilities": {"tools": {"listChanged": false}, "prompts": {"listChanged": false}},
                "serverInfo": {"name": "fastdiff", "title": "fastdiff", "version": "1.2.3"},
                "instructions": "Use the tools.",
            }})
        );
        let r = call(
            &s,
            json!({"jsonrpc": "2.0", "id": "a", "method": "initialize",
                   "params": {"protocolVersion": "1999-01-01"}}),
        );
        assert_eq!(r["id"], "a");
        assert_eq!(r["result"]["protocolVersion"], "2025-06-18");
    }

    #[test]
    fn ping_and_empty_lists() {
        let s = session();
        let r = call(&s, json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}));
        assert_eq!(r, json!({"jsonrpc": "2.0", "id": 2, "result": {}}));
        let r = call(
            &s,
            json!({"jsonrpc": "2.0", "id": 3, "method": "resources/list"}),
        );
        assert_eq!(r["result"], json!({"resources": []}));
        let r = call(
            &s,
            json!({"jsonrpc": "2.0", "id": 4, "method": "resources/templates/list"}),
        );
        assert_eq!(r["result"], json!({"resourceTemplates": []}));
    }

    #[test]
    fn tools_list() {
        let r = call(
            &session(),
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
        );
        assert_eq!(
            r["result"]["tools"],
            json!([
                {"name": "echo", "title": "Echo", "description": "Echoes its input",
                 "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}},
                 "annotations": {"readOnlyHint": true}},
                {"name": "state", "description": "Returns JSON",
                 "inputSchema": {"type": "object"},
                 "annotations": {"readOnlyHint": false}},
            ])
        );
    }

    #[test]
    fn tools_call_round_trip() {
        let (tx, rx) = mpsc::channel::<ToolCall>();
        let s = Session::new(info(), tx);
        let app = thread::spawn(move || {
            for call in rx {
                let result = match call.name.as_str() {
                    "echo" => match call.arguments["text"].as_str() {
                        Some(text) => ToolResult::Ok(text.to_owned()),
                        None => ToolResult::Err("text is missing".into()),
                    },
                    _ => ToolResult::Json(json!({"files": 2})),
                };
                call.reply(result);
            }
        });

        let r = call(
            &s,
            json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call",
                   "params": {"name": "echo", "arguments": {"text": "hi"}}}),
        );
        assert_eq!(
            r,
            json!({"jsonrpc": "2.0", "id": 7, "result": {"content": [{"type": "text", "text": "hi"}]}})
        );

        let r = call(
            &s,
            json!({"jsonrpc": "2.0", "id": 8, "method": "tools/call", "params": {"name": "echo"}}),
        );
        assert_eq!(
            r["result"],
            json!({"content": [{"type": "text", "text": "text is missing"}], "isError": true})
        );

        let r = call(
            &s,
            json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": {"name": "state"}}),
        );
        assert_eq!(
            r["result"],
            json!({"content": [{"type": "text", "text": "{\n  \"files\": 2\n}"}],
                   "structuredContent": {"files": 2}})
        );

        drop(s);
        app.join().unwrap();
    }

    #[test]
    fn tool_calls_name_their_client() {
        let (tx, rx) = mpsc::channel::<ToolCall>();
        let s = Session::new(info(), tx);
        let app = thread::spawn(move || {
            for call in rx {
                let who = format!("{:?} {:?}", call.client, call.session);
                call.reply(ToolResult::Ok(who));
            }
        });
        let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                          "params": {"protocolVersion": "2025-06-18", "clientInfo": {"name": "agent-x", "version": "1"}}});
        s.handle_value_from(init, Some("c1"));
        let call = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "echo"}});
        let text = |r: Value| r["result"]["content"][0]["text"].as_str().unwrap().to_string();
        assert_eq!(text(s.handle_value_from(call.clone(), Some("c1")).unwrap()), "Some(\"agent-x\") Some(\"c1\")");
        assert_eq!(text(s.handle_value_from(call.clone(), Some("c2")).unwrap()), "None Some(\"c2\")");
        s.forget("c1");
        assert_eq!(text(s.handle_value(call).unwrap()), "None None");
        drop(s);
        app.join().unwrap();
    }

    #[test]
    fn tool_calls_carry_the_client_hello() {
        let (tx, rx) = mpsc::channel::<ToolCall>();
        let s = Session::new(info(), tx);
        let app = thread::spawn(move || {
            for call in rx {
                let who = format!("{:?} {:?} {:?}", call.client, call.client_cwd, call.client_pid);
                call.reply(ToolResult::Ok(who));
            }
        });
        let cwd = std::env::current_dir().unwrap();
        s.client_hello("c1", Some(&json!({"cwd": cwd.to_str().unwrap(), "pid": 42})));
        // Only the first hello counts.
        s.client_hello("c1", Some(&json!({"cwd": "/elsewhere", "pid": 7})));
        let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                          "params": {"clientInfo": {"name": "agent-x", "version": "1"}}});
        s.handle_value_from(init, Some("c1"));
        // A relative cwd and a pid that is no u32 are left out.
        s.client_hello("c2", Some(&json!({"cwd": "relative/dir", "pid": -1})));
        s.client_hello("c3", None);
        // HTTP goes through the session, which ignores the hello like any notification.
        let hello = json!({"jsonrpc": "2.0", "method": CLIENT_HELLO, "params": {"cwd": cwd.to_str().unwrap(), "pid": 5}});
        assert_eq!(s.handle_value_from(hello, Some("h1")), None);

        let call = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "echo"}});
        let text = |from: &str| {
            let r = s.handle_value_from(call.clone(), Some(from)).unwrap();
            r["result"]["content"][0]["text"].as_str().unwrap().to_string()
        };
        assert_eq!(text("c1"), format!("Some(\"agent-x\") Some({cwd:?}) Some(42)"));
        assert_eq!(text("c2"), "None None None");
        assert_eq!(text("c3"), "None None None");
        assert_eq!(text("h1"), "None None None");
        s.forget("c1");
        assert_eq!(text("c1"), "None None None");
        drop(s);
        app.join().unwrap();
    }

    #[test]
    fn ended_connections_are_reported() {
        let (tx, _rx) = mpsc::channel();
        let (etx, erx) = mpsc::channel();
        let s = Session::new(info(), tx).with_ended(etx);
        // A connection that never initialized or said anything ends too.
        s.forget("c0");
        assert_eq!(erx.try_recv().as_deref(), Ok("c0"));
        let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                          "params": {"protocolVersion": "2025-06-18", "clientInfo": {"name": "agent-x", "version": "1"}}});
        s.handle_value_from(init, Some("c1"));
        s.forget("c1");
        assert_eq!(erx.try_recv().as_deref(), Ok("c1"));
        assert!(erx.try_recv().is_err());
    }

    #[test]
    fn tools_call_errors() {
        let s = session();
        let r = call(
            &s,
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "nope"}}),
        );
        assert_eq!(r["error"]["code"], codes::INVALID_PARAMS);
        assert!(r.get("result").is_none());

        // Nobody receives the call: a tool error, not a protocol error.
        let r = call(
            &s,
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "echo"}}),
        );
        assert_eq!(r["result"]["isError"], true);
        assert_eq!(r["result"]["content"][0]["text"], "fastdiff did not answer");
    }

    #[test]
    fn tools_call_times_out() {
        let (tx, rx) = mpsc::channel::<ToolCall>();
        let s = Session::new(info(), tx).with_tool_timeout(Duration::from_millis(50));
        let r = call(
            &s,
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "echo"}}),
        );
        assert_eq!(r["result"]["isError"], true);
        assert_eq!(r["result"]["content"][0]["text"], "fastdiff did not answer");
        // The call arrived, but too late to be answered.
        assert_eq!(rx.try_recv().unwrap().name, "echo");
    }

    #[test]
    fn prompts() {
        let s = session();
        let r = call(
            &s,
            json!({"jsonrpc": "2.0", "id": 1, "method": "prompts/list"}),
        );
        assert_eq!(
            r["result"]["prompts"],
            json!([{"name": "review", "description": "Review a file", "arguments": [
                {"name": "file", "description": "The file", "required": true},
                {"name": "focus", "description": "What to look at", "required": false},
            ]}])
        );

        let r = call(
            &s,
            json!({"jsonrpc": "2.0", "id": 2, "method": "prompts/get",
                   "params": {"name": "review", "arguments": {"file": "a.rs"}}}),
        );
        assert_eq!(
            r["result"],
            json!({"description": "Review a file", "messages": [
                {"role": "user", "content": {"type": "text", "text": "Review a.rs (all)"}}
            ]})
        );

        let r = call(
            &s,
            json!({"jsonrpc": "2.0", "id": 3, "method": "prompts/get",
                   "params": {"name": "review", "arguments": {"focus": "names"}}}),
        );
        assert_eq!(r["error"]["code"], codes::INVALID_PARAMS);
        assert!(r["error"]["message"].as_str().unwrap().contains("'file'"));

        let r = call(
            &s,
            json!({"jsonrpc": "2.0", "id": 4, "method": "prompts/get", "params": {"name": "x"}}),
        );
        assert_eq!(r["error"]["code"], codes::INVALID_PARAMS);
    }

    #[test]
    fn notifications_and_responses_get_no_answer() {
        let s = session();
        for message in [
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
                   "params": {"requestId": 1}}),
            json!({"jsonrpc": "2.0", "method": "no/such/notification"}),
            // What a GUI that takes no hello (HTTP, or an older version) does with it.
            json!({"jsonrpc": "2.0", "method": CLIENT_HELLO, "params": {"cwd": "/x", "pid": 1}}),
            json!({"jsonrpc": "2.0", "id": 5, "result": {}}),
        ] {
            assert_eq!(s.handle_text(&message.to_string()), None, "{message}");
        }
    }

    #[test]
    fn unknown_method() {
        let r = call(
            &session(),
            json!({"jsonrpc": "2.0", "id": 1, "method": "sampling/whatever"}),
        );
        assert_eq!(r["id"], 1);
        assert_eq!(r["error"]["code"], codes::METHOD_NOT_FOUND);
    }

    #[test]
    fn parse_error_and_invalid_requests() {
        let s = session();
        let r: Value = serde_json::from_str(&s.handle_text("{not json").unwrap()).unwrap();
        assert_eq!(r["id"], Value::Null);
        assert_eq!(r["error"]["code"], codes::PARSE_ERROR);

        let r = call(&s, json!(42));
        assert_eq!(r["error"]["code"], codes::INVALID_REQUEST);
        let r = call(&s, json!({"jsonrpc": "2.0", "id": 3}));
        assert_eq!(r["id"], 3);
        assert_eq!(r["error"]["code"], codes::INVALID_REQUEST);
        let r = call(&s, json!([]));
        assert_eq!(r["error"]["code"], codes::INVALID_REQUEST);
    }

    #[test]
    fn batches() {
        let s = session();
        let r = call(
            &s,
            json!([
                {"jsonrpc": "2.0", "id": 1, "method": "ping"},
                {"jsonrpc": "2.0", "method": "notifications/initialized"},
                {"jsonrpc": "2.0", "id": 2, "method": "nope"},
            ]),
        );
        assert_eq!(r.as_array().unwrap().len(), 2);
        assert_eq!(r[0]["result"], json!({}));
        assert_eq!(r[1]["error"]["code"], codes::METHOD_NOT_FOUND);

        let only_notifications = json!([{"jsonrpc": "2.0", "method": "notifications/initialized"}]);
        assert_eq!(s.handle_text(&only_notifications.to_string()), None);
    }
}
