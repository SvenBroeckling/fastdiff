//! The MCP server inside the app: starts and stops it from the settings and answers the tool
//! calls on the UI thread. Protocol and transports are in the `fastdiff-mcp` crate.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use fastdiff_annotations::{Change, Filter, Kind, NewAnnotation, Side};
use fastdiff_mcp::{Prompt, PromptArgument, ServerHandle, ServerInfo, Tool, ToolCall, ToolResult, Transport};
use gpui::{AnyWindowHandle, App, BorrowAppContext as _, Global, WeakEntity};
use serde_json::{Map, Value, json};

use crate::cli::{self, Args};
use crate::input::Request;
use crate::mcp_text as text;
use crate::textdiff::{self, DiffQuery};
use crate::ui::Workspace;
use crate::ui::annotations;
use crate::ui::state;

struct Mcp {
    /// The HTTP server and the local socket for `fastdiff --mcp`, each with its settings.
    http: Option<ServerHandle>,
    http_key: Option<String>,
    local: Option<ServerHandle>,
    local_key: Option<bool>,
    calls: std::sync::mpsc::Sender<ToolCall>,
    info: Arc<ServerInfo>,
    /// The window agents show things in.
    workspace: Option<(AnyWindowHandle, WeakEntity<Workspace>)>,
    /// What the servers are doing, for the settings dialog.
    http_status: String,
    local_status: String,
}

impl Global for Mcp {}

pub fn init(cx: &mut App) {
    let (tx, rx) = std::sync::mpsc::channel::<ToolCall>();
    let (atx, arx) = async_channel::unbounded::<ToolCall>();
    // Server threads → UI thread.
    std::thread::Builder::new()
        .name("mcp-calls".into())
        .spawn(move || {
            while let Ok(c) = rx.recv() {
                if atx.send_blocking(c).is_err() {
                    break;
                }
            }
        })
        .ok();
    cx.spawn(async move |cx| {
        while let Ok(call) = arx.recv().await {
            cx.update(|cx| handle(call, cx));
        }
    })
    .detach();
    cx.set_global(Mcp {
        http: None,
        http_key: None,
        local: None,
        local_key: None,
        calls: tx,
        info: Arc::new(server_info()),
        workspace: None,
        http_status: "HTTP: off".into(),
        local_status: "stdio: off".into(),
    });
    cx.observe_global::<state::AppState>(sync).detach();
    sync(cx);
}

/// The workspace of a window, where agents open comparisons.
pub fn register_workspace(window: AnyWindowHandle, ws: WeakEntity<Workspace>, cx: &mut App) {
    if cx.has_global::<Mcp>() {
        cx.update_global::<Mcp, _>(|m, _| {
            if m.workspace.as_ref().is_none_or(|(_, w)| w.upgrade().is_none()) {
                m.workspace = Some((window, ws));
            }
        });
    }
}

/// What the server is doing ("Listening on …", an error), for the settings dialog.
pub fn status(cx: &App) -> String {
    cx.try_global::<Mcp>().map(|m| format!("{}  ·  {}", m.local_status, m.http_status)).unwrap_or_default()
}

/// Start, stop or move the servers when the settings change.
fn sync(cx: &mut App) {
    let s = state::settings(cx);
    let http_key = s.mcp_enabled.then(|| s.mcp_address.trim().to_string());
    let stdio = s.mcp_stdio;
    let local_key = Some(stdio);
    let (calls, info) = {
        let m = cx.global::<Mcp>();
        (m.calls.clone(), m.info.clone())
    };
    if cx.global::<Mcp>().http_key != http_key {
        if let Some(h) = cx.update_global::<Mcp, _>(|m, _| m.http.take()) {
            h.stop();
        }
        let (handle, status) = match &http_key {
            None => (None, "HTTP: off".to_string()),
            Some(address) => match resolve_addr(address) {
                None => (None, format!("HTTP: not an address: {address}")),
                Some(addr) => match fastdiff_mcp::serve(info.clone(), Transport::Http(addr), calls.clone()) {
                    Ok(h) => {
                        let status = format!("HTTP: http://{}/mcp", h.local_addr().unwrap_or(addr));
                        (Some(h), status)
                    }
                    Err(e) => {
                        log::warn!("MCP over HTTP: {e}");
                        (None, format!("HTTP: not running ({e})"))
                    }
                },
            },
        };
        cx.update_global::<Mcp, _>(|m, _| {
            m.http = handle;
            m.http_key = http_key;
            m.http_status = status;
        });
    }
    if cx.global::<Mcp>().local_key != local_key {
        if let Some(h) = cx.update_global::<Mcp, _>(|m, _| m.local.take()) {
            h.stop();
        }
        let (handle, status) = if stdio {
            let ep = fastdiff_mcp::default_local_endpoint();
            let path = ep.path().display().to_string();
            match fastdiff_mcp::serve(info, Transport::Local(ep), calls) {
                Ok(h) => (Some(h), format!("stdio: ready for fastdiff --mcp ({path})")),
                // Another fastdiff window serves agents already; this one stays quiet.
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => (None, "stdio: served by another fastdiff window".into()),
                Err(e) => {
                    log::warn!("MCP over stdio: {e}");
                    (None, format!("stdio: not running ({e})"))
                }
            }
        } else {
            (None, "stdio: off".to_string())
        };
        cx.update_global::<Mcp, _>(|m, _| {
            m.local = handle;
            m.local_key = local_key;
            m.local_status = status;
        });
    }
}

fn resolve_addr(a: &str) -> Option<std::net::SocketAddr> {
    use std::net::ToSocketAddrs as _;
    a.parse().ok().or_else(|| a.to_socket_addrs().ok()?.next())
}

/// `fastdiff --mcp`: pass stdio to the running fastdiff's local socket, starting it if needed.
pub fn bridge() -> std::process::ExitCode {
    let ep = fastdiff_mcp::default_local_endpoint();
    let start = || {
        if let Ok(exe) = std::env::current_exe() {
            let _ = std::process::Command::new(exe)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
        }
    };
    let code = match fastdiff_mcp::bridge_stdio(&ep, start) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("fastdiff --mcp: {e}");
            1
        }
    };
    // A thread may still wait on stdin.
    std::process::exit(code);
}

// --- Tools -----------------------------------------------------------------------------------

fn tool(name: &str, title: &str, description: &str, read_only: bool, schema: Value) -> Tool {
    Tool {
        name: name.into(),
        title: Some(title.into()),
        description: description.into(),
        input_schema: schema,
        read_only,
    }
}

fn comparison_props() -> Map<String, Value> {
    let v = json!({
        "paths": {"type": "array", "items": {"type": "string"}, "description": "Like the fastdiff command line: files, folders or git revisions. Empty: uncommitted changes of the repository at cwd."},
        "cwd": {"type": "string", "description": "Absolute directory; relative paths and the git repository are taken from it."},
        "cached": {"type": "boolean", "description": "Compare HEAD with the index (staged changes)."},
        "repo": {"type": "string", "description": "The git repository, if not the one at cwd."},
        "files": {"type": "array", "items": {"type": "string"}, "description": "Only these files or folders of a folder or git comparison (paths inside the comparison)."}
    });
    v.as_object().cloned().unwrap_or_default()
}

fn with(mut base: Map<String, Value>, extra: Value, required: &[&str]) -> Value {
    if let Value::Object(e) = extra {
        base.extend(e);
    }
    json!({"type": "object", "properties": base, "required": required})
}

fn server_info() -> ServerInfo {
    let note = json!({
        "type": "object",
        "properties": {
            "file": {"type": "string", "description": "Absolute path, or relative to cwd."},
            "line": {"type": "integer", "minimum": 1},
            "end_line": {"type": "integer", "minimum": 1},
            "side": {"type": "string", "enum": ["old", "new"], "description": "\"old\": lines that exist only in the old version (old line numbers)."},
            "kind": {"type": "string", "enum": ["explanation", "issue", "suggestion", "question", "note"]},
            "body": {"type": "string"},
            "step": {"type": "integer", "minimum": 1, "description": "Position in the tour of the topic. Usually leave it out and set tour: true."}
        },
        "required": ["file", "line", "body"]
    });
    let tools = vec![
        tool(
            "diff",
            "Diff",
            text::DIFF,
            true,
            with(
                comparison_props(),
                json!({
                    "stat": {"type": "boolean", "description": "Only the changed files with line counts."},
                    "context": {"type": "integer", "minimum": 0, "description": "Context lines (default 3)."},
                    "ignore_whitespace": {"type": "boolean"},
                    "max_bytes": {"type": "integer", "description": "Stop adding files after this much text (default 200000)."}
                }),
                &[],
            ),
        ),
        tool(
            "show_diff",
            "Show a comparison",
            text::SHOW_DIFF,
            false,
            with(
                comparison_props(),
                json!({
                    "file": {"type": "string", "description": "A file of the comparison to show (path inside it, or absolute)."},
                    "line": {"type": "integer", "minimum": 1},
                    "side": {"type": "string", "enum": ["old", "new"]}
                }),
                &[],
            ),
        ),
        tool(
            "show_file",
            "Show a file",
            text::SHOW_FILE,
            false,
            json!({"type": "object", "properties": {
                "file": {"type": "string"}, "cwd": {"type": "string"}, "line": {"type": "integer", "minimum": 1}
            }, "required": ["file"]}),
        ),
        tool("get_view", "What the user sees", text::GET_VIEW, true, json!({"type": "object", "properties": {}})),
        tool(
            "goto",
            "Go to a line, annotation or bookmark",
            text::GOTO,
            false,
            json!({"type": "object", "properties": {
                "file": {"type": "string", "description": "A file on disk (absolute, or relative to cwd)."},
                "line": {"type": "integer", "minimum": 1, "description": "With file: the line (default 1)."},
                "side": {"type": "string", "enum": ["old", "new"], "description": "With file: \"old\" for a line of the old version."},
                "cwd": {"type": "string"},
                "annotation": {"type": "integer", "description": "An annotation id (from add_annotations or list_annotations)."},
                "bookmark": {"type": "string", "description": "A bookmark by name (exact, else the only one containing it) or id."},
                "new_tab": {"type": "boolean", "description": "Open it in a tab of its own."}
            }}),
        ),
        tool(
            "show_tour",
            "Start a tour",
            text::SHOW_TOUR,
            false,
            json!({"type": "object", "properties": {
                "topic": {"type": "string", "description": "The topic whose notes have steps."},
                "cwd": {"type": "string", "description": "The project of the tour (default: the open comparison's)."},
                "step": {"type": "integer", "minimum": 1, "description": "Start here (default: the first step)."}
            }, "required": ["topic"]}),
        ),
        tool(
            "add_annotations",
            "Annotate lines",
            text::ADD_ANNOTATIONS,
            false,
            json!({"type": "object", "properties": {
                "notes": {"type": "array", "items": note},
                "cwd": {"type": "string"},
                "topic": {"type": "string"},
                "author": {"type": "string", "description": "Your name, shown with the notes."},
                "tour": {"type": "boolean", "description": "Make the notes, in the order given, the steps of a tour of the topic (after its existing steps). Needs topic."}
            }, "required": ["notes"]}),
        ),
        tool(
            "list_annotations",
            "List annotations",
            text::LIST_ANNOTATIONS,
            true,
            json!({"type": "object", "properties": {
                "file": {"type": "string"}, "under": {"type": "string"}, "cwd": {"type": "string"},
                "topic": {"type": "string"}, "author": {"type": "string"}, "include_resolved": {"type": "boolean"}
            }}),
        ),
        tool(
            "update_annotation",
            "Change an annotation",
            text::UPDATE_ANNOTATION,
            false,
            json!({"type": "object", "properties": {
                "id": {"type": "integer"}, "body": {"type": "string"},
                "kind": {"type": "string", "enum": ["explanation", "issue", "suggestion", "question", "note"]},
                "line": {"type": "integer", "minimum": 1}, "end_line": {"type": "integer", "minimum": 1},
                "resolved": {"type": "boolean"},
                "step": {"type": "integer", "minimum": 0, "description": "New tour step; 0 takes the note out of the tour."}
            }, "required": ["id"]}),
        ),
        tool(
            "delete_annotations",
            "Delete annotations",
            text::DELETE_ANNOTATIONS,
            false,
            json!({"type": "object", "properties": {
                "ids": {"type": "array", "items": {"type": "integer"}},
                "topic": {"type": "string"}, "file": {"type": "string"}, "under": {"type": "string"},
                "author": {"type": "string"}, "cwd": {"type": "string"}
            }}),
        ),
    ];
    let arg = |name: &str, description: &str, required: bool| PromptArgument { name: name.into(), description: description.into(), required };
    let get = |a: &Map<String, Value>, k: &str| a.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let prompts = vec![
        Prompt {
            name: "review".into(),
            title: Some("Review changes".into()),
            description: "Review a change and leave the findings as annotations in fastdiff.".into(),
            arguments: vec![
                arg("cwd", "The repository or folder (absolute).", true),
                arg("what", "What to review, like the fastdiff command line (default: the uncommitted changes).", false),
                arg("focus", "What to look at especially.", false),
            ],
            render: Box::new(move |a| {
                let what = get(a, "what");
                text::PROMPT_REVIEW
                    .replace("{what}", if what.is_empty() { "the uncommitted changes" } else { &what })
                    .replace("{cwd}", &get(a, "cwd"))
                    .replace("{focus}", &match get(a, "focus") {
                        f if f.is_empty() => String::new(),
                        f => format!("Look especially at: {f}."),
                    })
            }),
        },
        Prompt {
            name: "explain".into(),
            title: Some("Explain a change".into()),
            description: "Walk the user through a change with annotations in reading order.".into(),
            arguments: vec![
                arg("cwd", "The repository or folder (absolute).", true),
                arg("what", "The change, like the fastdiff command line (default: the uncommitted changes).", false),
                arg("audience", "Who the explanation is for.", false),
            ],
            render: Box::new(move |a| {
                let what = get(a, "what");
                text::PROMPT_EXPLAIN
                    .replace("{what}", if what.is_empty() { "the uncommitted changes" } else { &what })
                    .replace("{cwd}", &get(a, "cwd"))
                    .replace("{audience}", &match get(a, "audience") {
                        x if x.is_empty() => String::new(),
                        x => format!(", for {x}"),
                    })
            }),
        },
        Prompt {
            name: "tour".into(),
            title: Some("Tour of a file".into()),
            description: "Explain a file with annotations on its key lines.".into(),
            arguments: vec![
                arg("file", "The file.", true),
                arg("cwd", "Directory for a relative file (absolute).", false),
                arg("question", "What the user wants to understand.", false),
            ],
            render: Box::new(move |a| {
                text::PROMPT_TOUR
                    .replace("{file}", &get(a, "file"))
                    .replace("{cwd}", &get(a, "cwd"))
                    .replace("{question}", &match get(a, "question") {
                        x if x.is_empty() => String::new(),
                        x => format!(", answering: {x}"),
                    })
            }),
        },
    ];
    ServerInfo {
        name: "fastdiff".into(),
        title: Some("fastdiff".into()),
        version: env!("CARGO_PKG_VERSION").into(),
        instructions: text::INSTRUCTIONS.into(),
        tools,
        prompts,
    }
}

// --- Calls -----------------------------------------------------------------------------------

fn s(args: &Value, k: &str) -> Option<String> {
    args.get(k).and_then(Value::as_str).map(str::to_string).filter(|v| !v.is_empty())
}

fn u(args: &Value, k: &str) -> Option<u32> {
    args.get(k).and_then(Value::as_u64).map(|v| v as u32)
}

fn b(args: &Value, k: &str) -> bool {
    args.get(k).and_then(Value::as_bool).unwrap_or(false)
}

fn strings(args: &Value, k: &str) -> Option<Vec<String>> {
    args.get(k).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
}

fn cwd(args: &Value) -> PathBuf {
    s(args, "cwd").map(PathBuf::from).unwrap_or_else(|| std::env::current_dir().unwrap_or_default())
}

/// `p` made absolute against `cwd`.
fn abs(p: &str, cwd: &Path) -> PathBuf {
    let p = Path::new(p);
    if p.is_absolute() { p.to_path_buf() } else { cwd.join(p) }
}

/// Where a topic applies: `under` if given, else the project (git work tree) of `cwd` when the
/// call names a topic and a `cwd`. Topics are per project, so the same topic name in two
/// repositories never mixes.
fn topic_scope(args: &Value, cwd: &Path) -> Option<PathBuf> {
    if let Some(u) = s(args, "under") {
        return Some(abs(&u, cwd));
    }
    (args.get("topic").is_some() && args.get("cwd").is_some() && args.get("file").is_none())
        .then(|| annotations::project_root(cwd))
}

fn comparison_args(args: &Value) -> Args {
    Args {
        paths: strings(args, "paths").unwrap_or_default(),
        cached: b(args, "cached"),
        repo: s(args, "repo").map(PathBuf::from),
        ..Default::default()
    }
}

fn handle(call: ToolCall, cx: &mut App) {
    let args = call.arguments.clone();
    match call.name.as_str() {
        "diff" => {
            let q = DiffQuery {
                paths: strings(&args, "paths").unwrap_or_default(),
                cwd: cwd(&args),
                cached: b(&args, "cached"),
                repo: s(&args, "repo").map(PathBuf::from),
                files: strings(&args, "files"),
                context: u(&args, "context").unwrap_or(3),
                stat_only: b(&args, "stat"),
                ignore_whitespace: b(&args, "ignore_whitespace"),
                max_bytes: u(&args, "max_bytes").map_or(200_000, |v| v as usize),
            };
            // Off the UI thread: a large comparison takes a while.
            cx.background_executor()
                .spawn(async move {
                    call.reply(match textdiff::diff(&q) {
                        Ok(t) => ToolResult::Ok(t),
                        Err(e) => ToolResult::Err(format!("{e:#}")),
                    });
                })
                .detach();
        }
        name => {
            let result = call_tool(name, &args, cx);
            call.reply(result.unwrap_or_else(ToolResult::Err));
        }
    }
}

/// A tool other than `diff`, on the UI thread.
pub(crate) fn call_tool(name: &str, args: &Value, cx: &mut App) -> Result<ToolResult, String> {
    let args = args.clone();
    {
        {
            let result = in_window(cx, |ws, window, cx| match name {
                "show_diff" => show_diff(&args, ws, window, cx),
                "show_file" => {
                    let file = s(&args, "file").ok_or("file is required")?;
                    let path = abs(&file, &cwd(&args));
                    if !path.is_file() {
                        return Err(format!("no such file: {}", path.display()));
                    }
                    ws.update(cx, |w, cx| w.show_file(&path, u(&args, "line").map(|l| l.saturating_sub(1)), window, cx));
                    window.activate_window();
                    Ok(ToolResult::Ok(format!("Showing {}", path.display())))
                }
                "get_view" => Ok(ToolResult::Json(ws.read(cx).view_info(cx))),
                "goto" => goto(&args, ws, window, cx),
                "show_tour" => {
                    let topic = s(&args, "topic").ok_or("topic is required")?;
                    let root = args.get("cwd").map(|_| annotations::project_root(&cwd(&args)));
                    let shown = ws.update(cx, |w, cx| w.start_tour(&topic, root, u(&args, "step"), window, cx));
                    window.activate_window();
                    match shown {
                        Some((i, n)) => Ok(ToolResult::Ok(format!("Showing step {i} of {n} of the tour {topic}."))),
                        None => Err(format!("the topic {topic} has no notes with steps; add them with tour: true")),
                    }
                }
                _ => Err(String::new()),
            });
            match result {
                Some(Err(e)) if e.is_empty() => annotation_call(name, &args, cx),
                Some(r) => r,
                None if matches!(name, "show_diff" | "show_file" | "get_view" | "show_tour" | "goto") => Err("No fastdiff window is open.".into()),
                None => annotation_call(name, &args, cx),
            }
        }
    }
}

/// Run `f` with the workspace and its window; None without one.
fn in_window<R>(
    cx: &mut App,
    f: impl FnOnce(&gpui::Entity<Workspace>, &mut gpui::Window, &mut App) -> Result<R, String>,
) -> Option<Result<R, String>> {
    let (handle, ws) = cx.global::<Mcp>().workspace.clone()?;
    let ws = ws.upgrade()?;
    handle.update(cx, |_, window, cx| f(&ws, window, cx)).ok()
}

fn show_diff(args: &Value, ws: &gpui::Entity<Workspace>, window: &mut gpui::Window, cx: &mut App) -> Result<ToolResult, String> {
    let cwd = cwd(args);
    let cargs = comparison_args(args);
    let req = cli::resolve_in(&cargs, &cwd).map_err(|e| format!("{e:#}"))?;
    if matches!(req, Request::Start) {
        return Err("nothing to compare: give paths, or a cwd inside a git repository".into());
    }
    let origin = cli::origin_in(&cargs, &cwd);
    let files = strings(args, "files");
    let side = s(args, "side").and_then(|v| v.parse::<Side>().ok());
    let file = s(args, "file");
    let line = u(args, "line").map(|l| l.saturating_sub(1));
    let mut note = String::new();
    ws.update(cx, |w, cx| {
        w.open_origin_request(req, origin, window, cx);
        match w.active_tree() {
            Some(tree) => {
                tree.update(cx, |t, cx| t.set_only(files.clone(), cx));
                if let Some(file) = &file {
                    let target = if Path::new(file).is_absolute() {
                        tree.read(cx).rel_path(Path::new(file), side)
                    } else {
                        let last = tree.read(cx).note_roots().len().saturating_sub(1);
                        Some((file.trim_start_matches("./").to_string(), if side == Some(Side::Old) { 0 } else { last }))
                    };
                    match target {
                        Some((rel, pane)) => tree.update(cx, |t, cx| t.reveal(rel, Some((pane, line.unwrap_or(0))), cx)),
                        None => note = format!(" ({file} is not in this comparison)"),
                    }
                }
            }
            None => {
                if let (Some(f), Some(l)) = (w.active_file_view(cx), line) {
                    let pane = if side == Some(Side::Old) { 0 } else { 1 };
                    f.update(cx, |f, cx| f.goto_line(pane, l, cx));
                }
            }
        }
    });
    window.activate_window();
    let title = ws.read(cx).active_title();
    Ok(ToolResult::Ok(format!("Showing {title}{note}")))
}

/// `goto`: exactly one of file (+ line, side), annotation or bookmark.
fn goto(args: &Value, ws: &gpui::Entity<Workspace>, window: &mut gpui::Window, cx: &mut App) -> Result<ToolResult, String> {
    let new_tab = b(args, "new_tab");
    let given = [args.get("file").is_some(), args.get("annotation").is_some(), args.get("bookmark").is_some()];
    if given.iter().filter(|&&g| g).count() != 1 {
        return Err("give exactly one of file, annotation, bookmark".into());
    }
    let shown = if let Some(file) = s(args, "file") {
        let path = abs(&file, &cwd(args));
        if !path.is_file() {
            return Err(format!("no such file: {}", path.display()));
        }
        let side = s(args, "side").map(|v| v.parse::<Side>().map_err(|e| e.to_string())).transpose()?;
        let line = u(args, "line").unwrap_or(1).max(1);
        let title = ws.update(cx, |w, cx| w.goto_location(&path, side, line, new_tab, window, cx));
        format!("Showing {}:{line} in {title}", path.display())
    } else if let Some(id) = args.get("annotation").and_then(Value::as_i64) {
        let store = annotations::store(cx).ok_or("the annotation database is not available")?;
        let a = store.get(id).map_err(|e| e.to_string())?.ok_or(format!("no annotation {id}"))?;
        let title = ws.update(cx, |w, cx| {
            w.goto_annotation(&a, new_tab, window, cx);
            w.active_title()
        });
        format!("Showing annotation {id} ({}:{}) in {title}", a.path.display(), a.line)
    } else {
        let want = args.get("bookmark").map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())).unwrap_or_default();
        let all = state::bookmarks(cx).to_vec();
        let lower = want.to_lowercase();
        let found = all
            .iter()
            .find(|b| b.name == want || b.id.to_string() == want)
            .or_else(|| {
                let hits: Vec<_> = all.iter().filter(|b| b.name.to_lowercase().contains(&lower)).collect();
                (hits.len() == 1).then(|| hits[0])
            })
            .cloned();
        let Some(bm) = found else {
            let names: Vec<_> = all.iter().map(|b| format!("{} (id {})", b.name, b.id)).collect();
            return Err(if names.is_empty() {
                "there are no bookmarks".into()
            } else {
                format!("no single bookmark matches {want:?}; bookmarks: {}", names.join(", "))
            });
        };
        let title = ws.update(cx, |w, cx| {
            w.goto_bookmark(&bm, window, cx);
            w.active_title()
        });
        format!("Showing bookmark {} in {title}", bm.name)
    };
    window.activate_window();
    Ok(ToolResult::Ok(shown))
}

fn kind(args: &Value) -> Result<Option<Kind>, String> {
    s(args, "kind").map(|k| k.parse::<Kind>().map_err(|e| e.to_string())).transpose()
}

fn annotation_call(name: &str, args: &Value, cx: &mut App) -> Result<ToolResult, String> {
    let store = annotations::store(cx).ok_or("the annotation database is not available")?;
    let cwd = cwd(args);
    let err = |e: fastdiff_annotations::Error| e.to_string();
    let result = match name {
        "add_annotations" => {
            let notes = args.get("notes").and_then(Value::as_array).ok_or("notes is required")?;
            let author = s(args, "author").unwrap_or_else(|| "agent".into());
            let topic = s(args, "topic");
            let tour = b(args, "tour");
            if tour && topic.is_none() {
                return Err("tour: true needs a topic".into());
            }
            // Steps go after the topic's existing ones.
            let mut next_step = match (&topic, tour) {
                (Some(t), true) => {
                    store
                        .list(&Filter {
                            topic: Some(t.clone()),
                            under: Some(annotations::project_root(&cwd)),
                            include_resolved: true,
                            ..Default::default()
                        })
                        .map_err(err)?
                        .iter()
                        .filter_map(|a| a.step)
                        .max()
                        .unwrap_or(0)
                        + 1
                }
                _ => 1,
            };
            let mut ids = Vec::new();
            for n in notes {
                let file = s(n, "file").ok_or("every note needs a file")?;
                let path = abs(&file, &cwd);
                let line = u(n, "line").ok_or("every note needs a line")?;
                let side = s(n, "side").map(|v| v.parse::<Side>().map_err(|e| e.to_string())).transpose()?;
                // The line's text on disk, so the note finds its line after edits.
                let anchor = if side == Some(Side::Old) {
                    String::new()
                } else {
                    std::fs::read_to_string(&path)
                        .ok()
                        .and_then(|t| t.lines().nth(line.saturating_sub(1) as usize).map(str::to_string))
                        .unwrap_or_default()
                };
                let a = store
                    .add(NewAnnotation {
                        path,
                        side,
                        line,
                        end_line: u(n, "end_line"),
                        anchor,
                        body: s(n, "body").unwrap_or_default(),
                        kind: kind(n)?.unwrap_or_default(),
                        author: author.clone(),
                        topic: topic.clone(),
                        step: match u(n, "step") {
                            Some(st) => Some(st),
                            None if tour => {
                                next_step += 1;
                                Some(next_step - 1)
                            }
                            None => None,
                        },
                    })
                    .map_err(err)?;
                ids.push(a.id);
            }
            ToolResult::Json(json!({ "ids": ids }))
        }
        "list_annotations" => {
            let filter = Filter {
                path: s(args, "file").map(|f| abs(&f, &cwd)),
                under: topic_scope(args, &cwd),
                topic: s(args, "topic"),
                author: s(args, "author"),
                include_resolved: b(args, "include_resolved"),
                ..Default::default()
            };
            return Ok(ToolResult::Json(json!({ "annotations": store.list(&filter).map_err(err)? })));
        }
        "update_annotation" => {
            let id = args.get("id").and_then(Value::as_i64).ok_or("id is required")?;
            let change = Change {
                body: s(args, "body"),
                kind: kind(args)?,
                line: u(args, "line"),
                end_line: u(args, "end_line"),
                resolved: args.get("resolved").and_then(Value::as_bool),
                step: u(args, "step"),
                ..Default::default()
            };
            ToolResult::Json(json!(store.update(id, change).map_err(err)?))
        }
        "delete_annotations" => {
            let n = match args.get("ids").and_then(Value::as_array) {
                Some(ids) => ids.iter().filter_map(Value::as_i64).filter(|&id| store.delete(id).unwrap_or(false)).count(),
                None => {
                    let filter = Filter {
                        path: s(args, "file").map(|f| abs(&f, &cwd)),
                        under: topic_scope(args, &cwd),
                        topic: s(args, "topic"),
                        author: s(args, "author"),
                        include_resolved: true,
                        ..Default::default()
                    };
                    if filter.path.is_none() && filter.under.is_none() && filter.topic.is_none() && filter.author.is_none() {
                        return Err("give ids, or at least one of topic, file, under, author".into());
                    }
                    store.delete_where(&filter).map_err(err)?
                }
            };
            ToolResult::Ok(format!("Deleted {n} annotation{}.", if n == 1 { "" } else { "s" }))
        }
        _ => return Err(format!("unknown tool {name}")),
    };
    annotations::changed(cx);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_and_prompts() {
        let info = server_info();
        let names: Vec<_> = info.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "diff",
                "show_diff",
                "show_file",
                "get_view",
                "goto",
                "show_tour",
                "add_annotations",
                "list_annotations",
                "update_annotation",
                "delete_annotations"
            ]
        );
        let review = info.prompts.iter().find(|p| p.name == "review").unwrap();
        let mut a = Map::new();
        a.insert("cwd".into(), json!("/src/x"));
        let t = (review.render)(&a);
        assert!(t.contains("the uncommitted changes in the repository or folder /src/x"), "{t}");
        assert!(!t.contains('{'), "{t}");
    }
}
