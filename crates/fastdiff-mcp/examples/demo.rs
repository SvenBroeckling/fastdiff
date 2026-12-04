//! A tiny MCP server to try the crate by hand.
//!
//! ```text
//! demo serve                  # local endpoint (see default_local_endpoint)
//! demo serve 127.0.0.1:8765   # HTTP on http://127.0.0.1:8765/mcp
//! demo bridge                 # stdio bridge; starts `demo serve` if needed
//! ```
//!
//! Set `FASTDIFF_MCP_ENDPOINT` to keep away from a running fastdiff.

use std::sync::Arc;
use std::sync::mpsc;

use fastdiff_mcp::{
    Prompt, PromptArgument, ServerInfo, Tool, ToolResult, Transport, bridge_stdio,
    default_local_endpoint, serve,
};
use serde_json::json;

fn info() -> ServerInfo {
    ServerInfo {
        name: "fastdiff-demo".into(),
        title: Some("fastdiff demo".into()),
        version: env!("CARGO_PKG_VERSION").into(),
        instructions: "A demo server with an echo tool.".into(),
        tools: vec![Tool {
            name: "echo".into(),
            title: Some("Echo".into()),
            description: "Returns the text it is given.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {"text": {"type": "string"}},
                "required": ["text"],
            }),
            read_only: true,
        }],
        prompts: vec![Prompt {
            name: "greet".into(),
            title: None,
            description: "Greets someone.".into(),
            arguments: vec![PromptArgument {
                name: "name".into(),
                description: "Who to greet".into(),
                required: true,
            }],
            render: Box::new(|args| {
                format!("Say hello to {}.", args["name"].as_str().unwrap_or("?"))
            }),
        }],
    }
}

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("bridge") => bridge_stdio(&default_local_endpoint(), || {
            let exe = std::env::current_exe().expect("own path");
            let _ = std::process::Command::new(exe)
                .arg("serve")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .spawn();
        }),
        Some("serve") => {
            let transport = match args.get(1) {
                Some(addr) => {
                    Transport::Http(addr.parse().expect("an address like 127.0.0.1:8765"))
                }
                None => Transport::Local(default_local_endpoint()),
            };
            let (tx, rx) = mpsc::channel();
            let handle = serve(Arc::new(info()), transport, tx)?;
            eprintln!("serving: {handle:?}");
            for call in rx {
                let text = call.arguments["text"].as_str().unwrap_or("").to_owned();
                call.reply(ToolResult::Ok(text));
            }
            Ok(())
        }
        _ => {
            eprintln!("usage: demo serve [ADDR] | demo bridge");
            Ok(())
        }
    }
}
