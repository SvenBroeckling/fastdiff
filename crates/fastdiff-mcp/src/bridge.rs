//! The stdio transport: `fastdiff --mcp` copies stdin and stdout to the
//! local endpoint of the running fastdiff. Also the other side of a hand-over:
//! `fastdiff a b` asks the running fastdiff to show a comparison.

use std::collections::HashSet;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::path::Path;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::local::{LocalEndpoint, Stream};
use crate::session::{CLIENT_HELLO, OPEN_CLOSED, OPEN_REQUEST, codes, error_response_for};

/// How long the bridge waits for a fastdiff it started.
const START_TIMEOUT: Duration = Duration::from_secs(10);

/// Without fastdiff, how often a line from the client makes the bridge try
/// to connect again (without starting one).
const RETRY_EVERY: Duration = Duration::from_secs(2);

/// How long [`hand_over`] waits for the answer that the comparison is shown.
const OPEN_ANSWER_TIMEOUT: Duration = Duration::from_secs(30);

/// The id under which the bridge sends a client's `initialize` again after
/// a reconnect. The answer to it is not passed on: the client got one.
const REPLAY_ID: &str = "fastdiff-bridge-replay";

/// The stdio transport: copies stdin lines to the local endpoint and its
/// replies to stdout.
///
/// If nothing listens on `endpoint`, it calls `start_server` and waits for
/// about 10 seconds. If that fails too, it answers every request on stdin
/// itself with a JSON-RPC error that says fastdiff must be running with its
/// stdio MCP setting on, and tries to connect again on a later line (at
/// most every 2 seconds).
///
/// When the fastdiff it talks to ends while stdin is still open, the bridge
/// connects again (to the fastdiff that took the endpoint over, or one it
/// starts) and sends the client's `initialize` and `notifications/initialized`
/// once more, so the client goes on without noticing. Requests that were
/// still waiting for an answer get an error.
///
/// Returns when stdin is closed. The caller should then exit the process: a
/// thread may still be blocked on stdin.
pub fn bridge_stdio(endpoint: &LocalEndpoint, start_server: impl Fn()) -> io::Result<()> {
    let connect = |start: bool| if start { connect_or_start(endpoint, &start_server) } else { endpoint.connect().ok() };
    let unreachable = format!(
        "fastdiff is not reachable (nothing listens on {}). Turn on \
         Settings › MCP Server › stdio (fastdiff --mcp) in fastdiff, or check that it can start.",
        endpoint.path().display()
    );
    relay(io::stdin(), io::stdout(), connect, &unreachable, RETRY_EVERY)
}

/// A connection to the endpoint, starting a fastdiff if nobody listens.
fn connect_or_start(endpoint: &LocalEndpoint, start_server: &impl Fn()) -> Option<Stream> {
    if let Ok(stream) = endpoint.connect() {
        return Some(stream);
    }
    start_server();
    let deadline = Instant::now() + START_TIMEOUT;
    while Instant::now() < deadline {
        thread::sleep(Duration::from_millis(200));
        if let Ok(stream) = endpoint.connect() {
            return Some(stream);
        }
    }
    None
}

/// What the relay's threads tell its loop.
enum Event {
    /// A line from the client (stdin).
    Line(Vec<u8>),
    /// The client closed stdin.
    InputEnded,
    /// Connection number `n` to fastdiff ended.
    ServerEnded(u64),
}

type Output = Arc<Mutex<Box<dyn Write + Send>>>;

/// What the relay remembers of the client, to connect again for it.
#[derive(Default)]
struct Client {
    /// Its `initialize` request.
    initialize: Option<Value>,
    /// Its `notifications/initialized` line.
    initialized: Option<Vec<u8>>,
    /// The ids (as JSON text) of its requests that fastdiff has not answered yet.
    pending: Arc<Mutex<HashSet<String>>>,
}

/// Copies lines between the client (`input`, `output`) and fastdiff (the
/// streams `connect` gives; its argument says whether it may start one)
/// until `input` ends. Without fastdiff it answers errors and tries again
/// on a client line at most every `retry`. See [`bridge_stdio`].
fn relay(
    input: impl Read + Send + 'static,
    output: impl Write + Send + 'static,
    connect: impl Fn(bool) -> Option<Stream>,
    unreachable: &str,
    retry: Duration,
) -> io::Result<()> {
    let output: Output = Arc::new(Mutex::new(Box::new(output)));
    let (events, inbox) = mpsc::channel::<Event>();
    let to_loop = events.clone();
    thread::Builder::new().name("mcp-bridge-in".into()).spawn(move || {
        let mut input = BufReader::new(input);
        let mut line = Vec::new();
        loop {
            line.clear();
            match input.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) if line.iter().all(u8::is_ascii_whitespace) => continue,
                Ok(_) => {
                    if to_loop.send(Event::Line(line.clone())).is_err() {
                        return;
                    }
                }
            }
        }
        let _ = to_loop.send(Event::InputEnded);
    })?;

    let mut client = Client::default();
    let mut number = 0;
    let mut stream = connect(true).and_then(|s| attach(s, number, &client, &output, &events).ok());
    let mut tried = Instant::now();
    if stream.is_none() {
        log::warn!("MCP bridge: {unreachable}");
    }
    while let Ok(event) = inbox.recv() {
        match event {
            Event::Line(mut line) => {
                if line.last() != Some(&b'\n') {
                    line.push(b'\n');
                }
                if stream.is_none() && tried.elapsed() >= retry {
                    tried = Instant::now();
                    number += 1;
                    stream = connect(false).and_then(|s| attach(s, number, &client, &output, &events).ok());
                }
                let Some(to) = &stream else {
                    // Its initialize still counts: sent again once fastdiff is there.
                    note_request(&mut client, &line, false);
                    if let Some(reply) = error_replies(String::from_utf8_lossy(&line).trim(), unreachable) {
                        write_out(&output, &reply.to_string());
                    }
                    continue;
                };
                note_request(&mut client, &line, true);
                // A write that fails means the connection is gone: its end
                // comes as an event, and the request gets its error then.
                let _ = (&*to).write_all(&line).and_then(|()| (&*to).flush());
            }
            Event::InputEnded => break,
            Event::ServerEnded(n) if n == number => {
                let message = "fastdiff ended while answering this request; try again";
                let pending: Vec<String> = client.pending.lock().unwrap().drain().collect();
                for id in pending {
                    let id = serde_json::from_str(&id).unwrap_or(Value::Null);
                    write_out(&output, &error_response_for(id, codes::SERVER_ERROR, message).to_string());
                }
                log::info!("MCP bridge: fastdiff ended, connecting again");
                number += 1;
                tried = Instant::now();
                stream = connect(true).and_then(|s| attach(s, number, &client, &output, &events).ok());
                if stream.is_none() {
                    log::warn!("MCP bridge: {unreachable}");
                }
            }
            Event::ServerEnded(_) => {}
        }
    }
    if let Some(stream) = stream {
        let _ = stream.shutdown(Shutdown::Both);
    }
    Ok(())
}

/// Remembers what the relay needs of a line from the client: its request id
/// until the answer comes (if `pending`), and its `initialize` for a
/// reconnect.
fn note_request(client: &mut Client, line: &[u8], pending: bool) {
    let Ok(message) = serde_json::from_slice::<Value>(line) else { return };
    for m in message.as_array().map_or_else(|| std::slice::from_ref(&message), Vec::as_slice) {
        let (Some(method), id) = (m.get("method").and_then(Value::as_str), m.get("id")) else { continue };
        match id {
            Some(id) => {
                if pending {
                    client.pending.lock().unwrap().insert(id.to_string());
                }
                if method == "initialize" {
                    client.initialize = Some(m.clone());
                }
            }
            None if method == "notifications/initialized" => client.initialized = Some(line.to_vec()),
            None => {}
        }
    }
}

/// Starts connection number `n`: sends the hello (and after a reconnect the
/// client's `initialize` again), then copies what fastdiff writes to the
/// client on a thread of its own, which reports the connection's end.
fn attach(stream: Stream, n: u64, client: &Client, output: &Output, events: &mpsc::Sender<Event>) -> io::Result<Stream> {
    let cwd = std::env::current_dir().ok();
    let mut opening = hello_line(cwd.as_deref(), std::process::id());
    if let Some(initialize) = &client.initialize {
        let mut again = initialize.clone();
        again["id"] = json!(REPLAY_ID);
        opening.push_str(&format!("{again}\n"));
        if let Some(line) = &client.initialized {
            opening.push_str(&String::from_utf8_lossy(line));
        }
    }
    (&stream).write_all(opening.as_bytes())?;
    (&stream).flush()?;
    let from_server = BufReader::new(stream.try_clone()?);
    let (output, events, pending) = (output.clone(), events.clone(), client.pending.clone());
    thread::Builder::new().name("mcp-bridge-out".into()).spawn(move || {
        for line in from_server.lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(message) = serde_json::from_str::<Value>(&line) {
                let id = message.get("id").filter(|_| message.get("method").is_none());
                if id.is_some_and(|id| id == REPLAY_ID) {
                    continue;
                }
                let mut pending = pending.lock().unwrap();
                for m in message.as_array().map_or_else(|| std::slice::from_ref(&message), Vec::as_slice) {
                    if let Some(id) = m.get("id").filter(|_| m.get("method").is_none()) {
                        pending.remove(&id.to_string());
                    }
                }
            }
            write_out(&output, &line);
        }
        let _ = events.send(Event::ServerEnded(n));
    })?;
    Ok(stream)
}

/// Writes one line to the client, flushed.
fn write_out(output: &Output, line: &str) {
    let mut out = output.lock().unwrap();
    let _ = writeln!(out, "{line}").and_then(|()| out.flush());
}

/// What became of a comparison handed over with [`hand_over`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Opened {
    /// The running fastdiff showed it, and it was closed since (or that
    /// fastdiff ended).
    Closed,
    /// The running fastdiff did not take it: one older than the hand-over,
    /// or it failed. The message says why.
    Refused(String),
}

/// Asks the fastdiff listening on `endpoint` to show a comparison (an
/// [`OPEN_REQUEST`] with `params`), and waits until it is closed again.
///
/// An error means nobody listens or the connection ended before an answer:
/// the caller should show the comparison itself then.
pub fn hand_over(endpoint: &LocalEndpoint, params: Value) -> io::Result<Opened> {
    let stream = endpoint.connect()?;
    hand_over_on(stream, params)
}

fn hand_over_on(stream: Stream, params: Value) -> io::Result<Opened> {
    let request = json!({"jsonrpc": "2.0", "id": 1, "method": OPEN_REQUEST, "params": params});
    (&stream).write_all(format!("{request}\n").as_bytes())?;
    (&stream).flush()?;
    // Something that never answers is no fastdiff (Windows: a port reused).
    stream.set_read_timeout(Some(OPEN_ANSWER_TIMEOUT))?;
    let reader = stream.try_clone()?;
    let mut answered = false;
    for line in BufReader::new(reader).lines() {
        let Ok(message) = serde_json::from_str::<Value>(&line?) else { continue };
        if !answered && message.get("id") == Some(&json!(1)) {
            if let Some(error) = message.get("error") {
                let text = error.get("message").and_then(Value::as_str).unwrap_or("refused");
                return Ok(Opened::Refused(text.to_string()));
            }
            answered = true;
            // From here it waits as long as the comparison stays open.
            stream.set_read_timeout(None)?;
        } else if answered && message.get("method").and_then(Value::as_str) == Some(OPEN_CLOSED) {
            return Ok(Opened::Closed);
        }
    }
    if answered {
        Ok(Opened::Closed)
    } else {
        Err(io::Error::new(io::ErrorKind::UnexpectedEof, "fastdiff ended before it answered"))
    }
}

/// The [`CLIENT_HELLO`] line: the bridge's working directory and process id.
/// A working directory that is not valid UTF-8 is left out rather than sent
/// mangled.
fn hello_line(cwd: Option<&Path>, pid: u32) -> String {
    let mut params = json!({"pid": pid});
    if let Some(cwd) = cwd.and_then(Path::to_str) {
        params["cwd"] = json!(cwd);
    }
    let hello = json!({"jsonrpc": "2.0", "method": CLIENT_HELLO, "params": params});
    format!("{hello}\n")
}

/// The error replies for one line of input, or `None` if it holds only
/// notifications or responses (or nothing).
fn error_replies(line: &str, message: &str) -> Option<Value> {
    if line.is_empty() {
        return None;
    }
    let reply = |request: &Value| -> Option<Value> {
        let id = request.get("id")?;
        request.get("method")?;
        Some(error_response_for(id.clone(), codes::SERVER_ERROR, message))
    };
    match serde_json::from_str::<Value>(line) {
        Err(e) => Some(error_response_for(
            Value::Null,
            codes::PARSE_ERROR,
            &format!("parse error: {e}"),
        )),
        Ok(Value::Array(batch)) => {
            let replies: Vec<Value> = batch.iter().filter_map(reply).collect();
            (!replies.is_empty()).then_some(Value::Array(replies))
        }
        Ok(request) => reply(&request),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn hello_names_cwd_and_pid() {
        let cwd = std::env::current_dir().unwrap();
        let line = hello_line(Some(&cwd), 42);
        assert!(line.ends_with('\n') && !line.trim_end().contains('\n'));
        let hello: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            hello,
            json!({"jsonrpc": "2.0", "method": CLIENT_HELLO,
                   "params": {"cwd": cwd.to_str().unwrap(), "pid": 42}})
        );
        let hello: Value = serde_json::from_str(&hello_line(None, 7)).unwrap();
        assert_eq!(hello["params"], json!({"pid": 7}));
    }

    #[cfg(unix)]
    const MUST: std::time::Duration = std::time::Duration::from_secs(10);

    /// The lines one side of a socket pair receives, as JSON, until `n` came.
    #[cfg(unix)]
    fn read_lines(from: &Stream, n: usize) -> Vec<Value> {
        from.set_read_timeout(Some(MUST)).unwrap();
        let mut reader = BufReader::new(from);
        (0..n)
            .map(|_| {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"))
            })
            .collect()
    }

    /// What fastdiff gets from a bridge: the hello first, then the client's lines.
    #[cfg(unix)]
    #[test]
    fn bridge_sends_the_hello_first() {
        let (gui, bridge) = Stream::pair().unwrap();
        let (_client_out, bridge_out) = Stream::pair().unwrap();
        let input = &b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}"[..];
        let bridge = Mutex::new(Some(bridge));
        relay(input, bridge_out, |_| bridge.lock().unwrap().take(), "none", RETRY_EVERY).unwrap();
        let lines = read_lines(&gui, 2);
        assert_eq!(lines[0]["method"], CLIENT_HELLO);
        assert_eq!(lines[0]["params"]["pid"], std::process::id());
        assert_eq!(lines[0]["params"]["cwd"], std::env::current_dir().unwrap().to_str().unwrap());
        assert_eq!(lines[1]["method"], "ping");
    }

    /// fastdiff ends while a call waits: the call gets an error, and the
    /// bridge connects again and tells the new fastdiff the client's
    /// `initialize` under its own id, whose answer the client never sees.
    #[cfg(unix)]
    #[test]
    fn bridge_connects_again() {
        let (first_gui, first) = Stream::pair().unwrap();
        let (second_gui, second) = Stream::pair().unwrap();
        let (client_in, bridge_in) = Stream::pair().unwrap();
        let (client_out, bridge_out) = Stream::pair().unwrap();
        let ends = Mutex::new(vec![second, first]);
        let relaying = thread::spawn(move || relay(bridge_in, bridge_out, |_| ends.lock().unwrap().pop(), "none", RETRY_EVERY));
        let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"clientInfo": {"name": "agent"}}});
        let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        let call = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "get_view"}});
        (&client_in).write_all(format!("{init}\n{initialized}\n{call}\n").as_bytes()).unwrap();
        assert_eq!(read_lines(&first_gui, 4)[3]["id"], 2);
        (&first_gui).write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n").unwrap();
        // The answer to initialize, then the error for the call that was still waiting.
        let out = read_lines(&client_out, 1);
        assert_eq!(out[0]["id"], 1);
        drop(first_gui);
        let out = read_lines(&client_out, 1);
        assert_eq!((out[0]["id"].clone(), out[0]["error"]["code"].clone()), (json!(2), json!(codes::SERVER_ERROR)), "{out:?}");

        let again = read_lines(&second_gui, 3);
        assert_eq!(again[0]["method"], CLIENT_HELLO);
        assert_eq!((again[1]["method"].clone(), again[1]["id"].clone()), (json!("initialize"), json!(REPLAY_ID)));
        assert_eq!(again[1]["params"], init["params"]);
        assert_eq!(again[2], initialized);
        (&second_gui).write_all(format!("{}\n", json!({"jsonrpc": "2.0", "id": REPLAY_ID, "result": {}})).as_bytes()).unwrap();
        (&client_in).write_all(format!("{call}\n").as_bytes()).unwrap();
        assert_eq!(read_lines(&second_gui, 1)[0]["id"], 2);
        (&second_gui).write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"ok\":true}}\n").unwrap();
        // The replayed initialize's answer was not passed on.
        assert_eq!(read_lines(&client_out, 1)[0]["result"]["ok"], true);
        drop(client_in);
        relaying.join().unwrap().unwrap();
    }

    /// Without fastdiff, every request gets an error.
    #[cfg(unix)]
    #[test]
    fn bridge_without_fastdiff_answers_errors() {
        let (client_out, bridge_out) = Stream::pair().unwrap();
        let input = &b"{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"initialize\"}\n"[..];
        relay(input, bridge_out, |_| None, "not running", RETRY_EVERY).unwrap();
        let out = read_lines(&client_out, 1);
        assert_eq!(out[0]["error"]["message"], "not running");
        assert_eq!(out[0]["id"], 7);
    }

    /// Without fastdiff at first: a later line tries again, without
    /// starting one, and the client's initialize goes to the new fastdiff.
    #[cfg(unix)]
    #[test]
    fn bridge_tries_again_later() {
        let (gui, bridge) = Stream::pair().unwrap();
        let (client_in, bridge_in) = Stream::pair().unwrap();
        let (client_out, bridge_out) = Stream::pair().unwrap();
        let tries = Arc::new(Mutex::new(Vec::new()));
        let later = Mutex::new(Some(bridge));
        let log = tries.clone();
        let connect = move |start: bool| {
            log.lock().unwrap().push(start);
            // The first try (which may start fastdiff) and the first retry find nothing.
            if log.lock().unwrap().len() <= 2 { None } else { later.lock().unwrap().take() }
        };
        let relaying = thread::spawn(move || relay(bridge_in, bridge_out, connect, "none", Duration::ZERO));
        let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}});
        (&client_in).write_all(format!("{init}\n").as_bytes()).unwrap();
        assert_eq!(read_lines(&client_out, 1)[0]["error"]["message"], "none");
        let ping = json!({"jsonrpc": "2.0", "id": 2, "method": "ping"});
        (&client_in).write_all(format!("{ping}\n").as_bytes()).unwrap();
        // The hello, the client's initialize under the bridge's id, then the line.
        let lines = read_lines(&gui, 3);
        assert_eq!(lines[0]["method"], CLIENT_HELLO);
        assert_eq!((lines[1]["method"].clone(), lines[1]["id"].clone()), (json!("initialize"), json!(REPLAY_ID)));
        assert_eq!(lines[2]["id"], 2);
        assert_eq!(*tries.lock().unwrap(), [true, false, false]);
        (&gui).write_all(format!("{}\n", json!({"jsonrpc": "2.0", "id": REPLAY_ID, "result": {}})).as_bytes()).unwrap();
        (&gui).write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{}}\n").unwrap();
        assert_eq!(read_lines(&client_out, 1)[0]["id"], 2);
        drop(client_in);
        relaying.join().unwrap().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn hand_over_waits_for_the_close() {
        let answer = |lines: &[Value]| {
            let (gui, cli) = Stream::pair().unwrap();
            let waiting = thread::spawn(move || hand_over_on(cli, json!({"paths": ["a", "b"]})));
            let request = read_lines(&gui, 1);
            assert_eq!((request[0]["method"].clone(), request[0]["params"]["paths"][1].clone()), (json!(OPEN_REQUEST), json!("b")));
            for l in lines {
                (&gui).write_all(format!("{l}\n").as_bytes()).unwrap();
            }
            drop(gui);
            waiting.join().unwrap()
        };
        let ok = json!({"jsonrpc": "2.0", "id": 1, "result": {}});
        let closed = json!({"jsonrpc": "2.0", "method": OPEN_CLOSED});
        assert_eq!(answer(&[ok.clone(), closed]).unwrap(), Opened::Closed);
        assert_eq!(answer(&[ok]).unwrap(), Opened::Closed, "fastdiff ended after showing it");
        let old = error_response_for(json!(1), codes::METHOD_NOT_FOUND, "method not found: fastdiff/open");
        assert_eq!(answer(&[old]).unwrap(), Opened::Refused("method not found: fastdiff/open".into()));
        assert!(answer(&[]).is_err(), "no answer: show it yourself");
    }

    #[test]
    fn errors_without_gui() {
        let r = error_replies(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#,
            "no gui",
        )
        .unwrap();
        assert_eq!(
            r,
            json!({"jsonrpc": "2.0", "id": 1, "error": {"code": codes::SERVER_ERROR, "message": "no gui"}})
        );
        assert_eq!(
            error_replies(
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
                "x"
            ),
            None
        );
        assert_eq!(error_replies("", "x"), None);
        let r = error_replies("nope", "x").unwrap();
        assert_eq!(r["error"]["code"], codes::PARSE_ERROR);
        let r = error_replies(
            r#"[{"jsonrpc":"2.0","id":"a","method":"ping"},{"jsonrpc":"2.0","method":"n"}]"#,
            "x",
        )
        .unwrap();
        assert_eq!(r.as_array().unwrap().len(), 1);
        assert_eq!(r[0]["id"], "a");
    }
}
