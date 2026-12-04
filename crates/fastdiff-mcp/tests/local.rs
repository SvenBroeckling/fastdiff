//! The local endpoint (Unix domain socket).
#![cfg(unix)]

mod common;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fastdiff_mcp::{LocalEndpoint, Transport, serve};
use serde_json::{Value, json};

/// A fresh, short directory (socket paths are limited to about 100 bytes).
fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let dir = std::env::temp_dir().join(format!("fdmcp-{name}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn local_endpoint() {
    let dir = temp_dir("ep");
    let path = dir.join("mcp.sock");
    // A socket file left behind by a dead process is replaced.
    drop(UnixListener::bind(&path).unwrap());
    assert!(path.exists());

    let endpoint = LocalEndpoint::new(&path);
    let handle = serve(
        common::info(),
        Transport::Local(endpoint.clone()),
        common::app(),
    )
    .unwrap();
    assert_eq!(handle.local_addr(), None);

    // A second server on the same endpoint is refused.
    let err = serve(common::info(), Transport::Local(endpoint), common::app()).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);

    let mut stream = UnixStream::connect(&path).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let lines = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
               "params": {"protocolVersion": "2024-11-05"}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
               "params": {"name": "echo", "arguments": {"text": "local"}}}),
    ];
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    stream.write_all(text.as_bytes()).unwrap();

    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut replies = Vec::new();
    for _ in 0..2 {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        replies.push(serde_json::from_str::<Value>(&line).unwrap());
    }
    replies.sort_by_key(|r| r["id"].as_i64());
    assert_eq!(replies[0]["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(
        replies[1]["result"],
        json!({"content": [{"type": "text", "text": "echo: local"}]})
    );

    // Stop closes the connection and removes the socket file.
    handle.stop();
    let mut line = String::new();
    assert_eq!(reader.read_line(&mut line).unwrap(), 0);
    assert!(!path.exists());
    std::fs::remove_dir_all(&dir).unwrap();
}
