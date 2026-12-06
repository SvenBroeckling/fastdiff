//! The stdio transport: `fastdiff --mcp` copies stdin and stdout to the
//! local endpoint of the running GUI.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::local::{LocalEndpoint, Stream};
use crate::session::{CLIENT_HELLO, codes, error_response_for};

/// How long the bridge waits for a GUI it started.
const START_TIMEOUT: Duration = Duration::from_secs(10);

/// The stdio transport: copies stdin lines to the GUI's local endpoint and
/// its replies to stdout.
///
/// If nothing listens on `endpoint`, it calls `start_gui` once and retries
/// for about 10 seconds. If that fails too, it answers every request on
/// stdin itself with a JSON-RPC error that says fastdiff must be running
/// with its stdio MCP setting on.
///
/// Returns when stdin or the connection to the GUI is closed. The caller
/// should then exit the process: a thread may still be blocked on stdin.
pub fn bridge_stdio(endpoint: &LocalEndpoint, start_gui: impl FnOnce()) -> io::Result<()> {
    let stream = match endpoint.connect() {
        Ok(stream) => Some(stream),
        Err(_) => {
            start_gui();
            wait_for_gui(endpoint)
        }
    };
    match stream {
        Some(stream) => forward(stream, io::stdin(), io::stdout()),
        None => answer_without_gui(endpoint),
    }
}

fn wait_for_gui(endpoint: &LocalEndpoint) -> Option<Stream> {
    let deadline = Instant::now() + START_TIMEOUT;
    while Instant::now() < deadline {
        thread::sleep(Duration::from_millis(200));
        if let Ok(stream) = endpoint.connect() {
            return Some(stream);
        }
    }
    None
}

/// Sends the hello, then copies lines between `input`/`output` (stdin and
/// stdout) and the GUI until one side closes.
fn forward(
    stream: Stream,
    input: impl Read + Send + 'static,
    output: impl Write + Send + 'static,
) -> io::Result<()> {
    let cwd = std::env::current_dir().ok();
    let hello = hello_line(cwd.as_deref(), std::process::id());
    (&stream).write_all(hello.as_bytes())?;
    (&stream).flush()?;

    let (done, finished) = mpsc::channel::<()>();

    let from_gui = stream.try_clone()?;
    let done_out = done.clone();
    thread::Builder::new()
        .name("mcp-bridge-out".into())
        .spawn(move || {
            if let Err(e) = copy_lines(BufReader::new(from_gui), output) {
                log::debug!("MCP bridge: GUI to stdout ended: {e}");
            }
            let _ = done_out.send(());
        })?;

    let mut to_gui = stream.try_clone()?;
    thread::Builder::new()
        .name("mcp-bridge-in".into())
        .spawn(move || {
            if let Err(e) = copy_lines(BufReader::new(input), &mut to_gui) {
                log::debug!("MCP bridge: stdin to GUI ended: {e}");
            }
            let _ = done.send(());
        })?;

    let _ = finished.recv();
    let _ = stream.shutdown(Shutdown::Both);
    Ok(())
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

/// Copies newline-terminated messages, flushing after each one.
fn copy_lines(mut from: impl BufRead, mut to: impl Write) -> io::Result<()> {
    let mut line = Vec::new();
    loop {
        line.clear();
        if from.read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        if line.last() != Some(&b'\n') {
            line.push(b'\n');
        }
        to.write_all(&line)?;
        to.flush()?;
    }
}

/// Answers every request with an error because no GUI is reachable.
fn answer_without_gui(endpoint: &LocalEndpoint) -> io::Result<()> {
    let message = format!(
        "fastdiff is not reachable (nothing listens on {}). Turn on \
         Settings › MCP Server › stdio (fastdiff --mcp) in fastdiff, or check that it can start.",
        endpoint.path().display()
    );
    log::warn!("MCP bridge: {message}");
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    let mut line = String::new();
    loop {
        line.clear();
        if stdin.lock().read_line(&mut line)? == 0 {
            return Ok(());
        }
        if let Some(reply) = error_replies(line.trim(), &message) {
            writeln!(stdout, "{reply}")?;
            stdout.flush()?;
        }
    }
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
    fn copy_lines_adds_missing_newlines() {
        let mut out = Vec::new();
        copy_lines(&b"{\"a\":1}\n\n  \n{\"b\":2}"[..], &mut out).unwrap();
        assert_eq!(out, b"{\"a\":1}\n{\"b\":2}\n");
    }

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

    /// What the GUI gets from a bridge: the hello first, then the client's lines.
    #[cfg(unix)]
    #[test]
    fn bridge_sends_the_hello_first() {
        let (gui, bridge) = Stream::pair().unwrap();
        let (client_out, bridge_out) = Stream::pair().unwrap();
        let input = &b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n"[..];
        forward(bridge, input, bridge_out).unwrap();
        gui.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
        let lines: Vec<Value> = BufReader::new(gui)
            .lines()
            .map(|l| serde_json::from_str(&l.unwrap()).unwrap())
            .collect();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(lines[0]["method"], CLIENT_HELLO);
        assert_eq!(lines[0]["params"]["pid"], std::process::id());
        assert_eq!(lines[0]["params"]["cwd"], std::env::current_dir().unwrap().to_str().unwrap());
        assert_eq!(lines[1]["method"], "ping");
        drop(client_out);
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
