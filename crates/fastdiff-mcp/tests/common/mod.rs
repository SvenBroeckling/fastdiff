//! Shared test fixtures.

use std::sync::Arc;
use std::sync::mpsc::{self, Sender};
use std::thread;

use fastdiff_mcp::{Prompt, PromptArgument, ServerInfo, Tool, ToolCall, ToolResult};
use serde_json::json;

pub fn info() -> Arc<ServerInfo> {
    Arc::new(ServerInfo {
        name: "fastdiff".into(),
        title: None,
        version: "0.0.0".into(),
        instructions: "Test server.".into(),
        tools: vec![Tool {
            name: "echo".into(),
            title: None,
            description: "Echoes text".into(),
            input_schema: json!({"type": "object", "properties": {"text": {"type": "string"}}}),
            read_only: true,
        }],
        prompts: vec![Prompt {
            name: "hello".into(),
            title: None,
            description: "Says hello".into(),
            arguments: vec![PromptArgument {
                name: "who".into(),
                description: "Who to greet".into(),
                required: true,
            }],
            render: Box::new(|args| format!("Hello {}", args["who"].as_str().unwrap_or("?"))),
        }],
    })
}

/// A channel whose tool calls are answered by a thread, like the app does.
pub fn app() -> Sender<ToolCall> {
    let (tx, rx) = mpsc::channel::<ToolCall>();
    thread::spawn(move || {
        for call in rx {
            let text = call.arguments["text"].as_str().unwrap_or("").to_owned();
            call.reply(ToolResult::Ok(format!("echo: {text}")));
        }
    });
    tx
}
