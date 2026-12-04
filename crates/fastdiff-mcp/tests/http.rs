//! The HTTP transport, spoken to with a raw TCP stream.

mod common;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use fastdiff_mcp::{Transport, serve};
use serde_json::{Value, json};

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.body).expect("JSON body")
    }
}

fn request(addr: SocketAddr, method: &str, body: &str, headers: &[(&str, &str)]) -> Reply {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut text = format!(
        "{method} /mcp HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\
         Content-Type: application/json\r\nAccept: application/json, text/event-stream\r\n\
         Content-Length: {}\r\n",
        body.len()
    );
    for (name, value) in headers {
        text.push_str(&format!("{name}: {value}\r\n"));
    }
    text.push_str("\r\n");
    text.push_str(body);
    stream.write_all(text.as_bytes()).unwrap();

    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").expect("a full response");
    let mut lines = head.lines();
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(n, v)| (n.trim().to_owned(), v.trim().to_owned()))
        .collect();
    Reply {
        status,
        headers,
        body: body.to_owned(),
    }
}

fn post(addr: SocketAddr, body: Value) -> Reply {
    request(addr, "POST", &body.to_string(), &[])
}

#[test]
fn http_transport() {
    let handle = serve(
        common::info(),
        Transport::Http("127.0.0.1:0".parse().unwrap()),
        common::app(),
    )
    .unwrap();
    let addr = handle.local_addr().unwrap();
    assert_ne!(addr.port(), 0);

    let r = post(
        addr,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
               "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                          "clientInfo": {"name": "test", "version": "1"}}}),
    );
    assert_eq!(r.status, 200);
    assert!(
        r.header("Content-Type")
            .unwrap()
            .starts_with("application/json")
    );
    assert_eq!(r.header("Mcp-Session-Id").map(str::len), Some(32));
    let body = r.json();
    assert_eq!(body["id"], 1);
    assert_eq!(body["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(body["result"]["serverInfo"]["name"], "fastdiff");
    let session = r.header("Mcp-Session-Id").unwrap().to_owned();

    // A notification gets 202 and no body.
    let r = request(
        addr,
        "POST",
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        &[("Mcp-Session-Id", &session)],
    );
    assert_eq!(r.status, 202);
    assert_eq!(r.body, "");

    let r = post(
        addr,
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
               "params": {"name": "echo", "arguments": {"text": "hi"}}}),
    );
    assert_eq!(r.status, 200);
    assert_eq!(
        r.json(),
        json!({"jsonrpc": "2.0", "id": 2,
               "result": {"content": [{"type": "text", "text": "echo: hi"}]}})
    );

    // Batches answer with an array.
    let r = post(
        addr,
        json!([{"jsonrpc": "2.0", "id": 3, "method": "ping"},
               {"jsonrpc": "2.0", "id": 4, "method": "prompts/get",
                "params": {"name": "hello", "arguments": {"who": "you"}}}]),
    );
    let body = r.json();
    assert_eq!(body[0]["result"], json!({}));
    assert_eq!(
        body[1]["result"]["messages"][0]["content"]["text"],
        "Hello you"
    );

    let r = request(addr, "POST", "{oops", &[]);
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["error"]["code"], -32700);

    // DNS rebinding protection.
    let ping = r#"{"jsonrpc":"2.0","id":5,"method":"ping"}"#;
    let r = request(addr, "POST", ping, &[("Origin", "http://evil.example")]);
    assert_eq!(r.status, 403);
    let r = request(addr, "POST", ping, &[("Origin", "http://localhost:6274")]);
    assert_eq!(r.status, 200);
    assert_eq!(
        r.header("Access-Control-Allow-Origin"),
        Some("http://localhost:6274")
    );

    assert_eq!(request(addr, "GET", "", &[]).status, 405);
    assert_eq!(request(addr, "DELETE", "", &[]).status, 405);
    assert_eq!(request(addr, "OPTIONS", "", &[]).status, 204);

    handle.stop();
    // The listening socket is closed soon after stop.
    let mut refused = false;
    for _ in 0..50 {
        if TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_err() {
            refused = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(refused, "server still accepts connections after stop");
}

#[test]
fn http_rejects_large_bodies() {
    let handle = serve(
        common::info(),
        Transport::Http("127.0.0.1:0".parse().unwrap()),
        common::app(),
    )
    .unwrap();
    let addr = handle.local_addr().unwrap();
    // Only the header claims a large body; the server must refuse early.
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(
        stream,
        "POST /mcp HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: 9000000\r\n\r\n"
    )
    .unwrap();
    let mut raw = String::new();
    let _ = stream.read_to_string(&mut raw);
    assert!(raw.starts_with("HTTP/1.1 413"), "{raw}");
}
