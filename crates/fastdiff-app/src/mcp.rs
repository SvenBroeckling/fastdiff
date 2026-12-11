//! The MCP server inside the app: starts and stops it from the settings and answers the tool
//! calls on the UI thread. Protocol and transports are in the `fastdiff-mcp` crate.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use fastdiff_annotations::review::YOU;
use fastdiff_annotations::{Change, Filter, Kind, NewAnnotation, Side, Store};
use fastdiff_mcp::{OpenRequest, Opened, Prompt, PromptArgument, ServerHandle, ServerInfo, Session, Tool, ToolCall, ToolResult, Transport};
use gpui::{AnyWindowHandle, App, BorrowAppContext as _, Global, WeakEntity};
use serde_json::{Map, Value, json};

use crate::cli::{self, Args};
use crate::headless_review::{self, Comparison};
use crate::input::Request;
use crate::mcp_text as text;
use crate::textdiff::{self, DiffQuery};
use crate::ui::Workspace;
use crate::ui::agent_status;
use crate::ui::annotations;
use crate::ui::state;

struct Mcp {
    /// The HTTP server and the local socket for `fastdiff --mcp`, each with its settings.
    http: Option<ServerHandle>,
    http_key: Option<String>,
    local: Option<ServerHandle>,
    local_key: Option<bool>,
    calls: std::sync::mpsc::Sender<ToolCall>,
    /// Told the id of every stdio connection that ends.
    ended: std::sync::mpsc::Sender<String>,
    /// Gets the comparisons handed over from the command line.
    opens: std::sync::mpsc::Sender<OpenRequest>,
    /// The one strong sender of the UI thread's channel: closing the channel wakes its reader,
    /// which must happen on the UI thread (when the app ends), not on a forwarding thread.
    _events: async_channel::Sender<Event>,
    info: Arc<ServerInfo>,
    /// The windows agents show things in, one per project.
    windows: Vec<ProjectWindow>,
    /// The project of a folder, as [`project_key`] found it.
    projects: std::collections::HashMap<PathBuf, PathBuf>,
    /// What the servers are doing, for the settings dialog.
    http_status: String,
    local_status: String,
    /// Another fastdiff has the local endpoint: this one takes it over when that one ends.
    local_taken: bool,
}

/// A window and the project it is for.
struct ProjectWindow {
    /// The repository (its common git dir, shared by all its worktrees) or the folder. None: a
    /// window of every project (tests).
    project: Option<PathBuf>,
    handle: AnyWindowHandle,
    ws: WeakEntity<Workspace>,
}

/// How long `fastdiff --serve` stays without a window and without an agent before it ends.
const IDLE_EXIT: std::time::Duration = std::time::Duration::from_secs(60);

impl Global for Mcp {}

/// What the server threads pass to the UI thread.
enum Event {
    Call(ToolCall),
    /// A stdio connection ended (its id, as in [`ToolCall::session`]).
    Ended(String),
    /// A comparison handed over from the command line.
    Open(OpenRequest),
}

/// Pass what arrives on `rx` to the UI thread's channel, on a thread of its own. The thread
/// holds the channel weakly: only the UI thread closes it (see `Mcp::_events`).
fn forward<T: Send + 'static>(name: &str, rx: std::sync::mpsc::Receiver<T>, to: &async_channel::Sender<Event>, wrap: fn(T) -> Event) {
    let to = to.downgrade();
    let spawned = std::thread::Builder::new().name(name.into()).spawn(move || {
        while let Ok(v) = rx.recv() {
            if to.upgrade().is_none_or(|to| to.send_blocking(wrap(v)).is_err()) {
                break;
            }
        }
    });
    if let Err(e) = spawned {
        log::warn!("MCP {name} thread: {e}");
    }
}

pub fn init(cx: &mut App) {
    let (tx, rx) = std::sync::mpsc::channel::<ToolCall>();
    let (etx, erx) = std::sync::mpsc::channel::<String>();
    let (otx, orx) = std::sync::mpsc::channel::<OpenRequest>();
    let (atx, arx) = async_channel::unbounded::<Event>();
    // Server threads → UI thread.
    forward("mcp-calls", rx, &atx, Event::Call);
    forward("mcp-ended", erx, &atx, Event::Ended);
    forward("mcp-opens", orx, &atx, Event::Open);
    cx.spawn(async move |cx| {
        while let Ok(event) = arx.recv().await {
            cx.update(|cx| match event {
                Event::Call(call) => handle(call, cx),
                Event::Ended(id) => connection_ended(&id, cx),
                Event::Open(request) => open_handed_over(request, cx),
            });
        }
    })
    .detach();
    cx.set_global(Mcp {
        http: None,
        http_key: None,
        local: None,
        local_key: None,
        calls: tx,
        ended: etx,
        opens: otx,
        _events: atx,
        info: Arc::new(server_info()),
        windows: Vec::new(),
        projects: Default::default(),
        http_status: "HTTP: off".into(),
        local_status: "stdio: off".into(),
        local_taken: false,
    });
    cx.observe_global::<state::AppState>(sync).detach();
    sync(cx);
}

/// The workspace of a window for `project` (see [`project_key`]), where agents of that project
/// and comparisons of it from the command line open. None: a window for every project (tests).
pub fn register_workspace(window: AnyWindowHandle, ws: WeakEntity<Workspace>, project: Option<PathBuf>, cx: &mut App) {
    if cx.has_global::<Mcp>() {
        cx.update_global::<Mcp, _>(|m, _| {
            m.windows.retain(|w| w.ws.upgrade().is_some());
            m.windows.push(ProjectWindow { project, handle: window, ws });
        });
    }
}

/// The project of folder `dir`: its git repository's common dir (all worktrees of a repository
/// share it), else the folder itself.
pub fn project_key(dir: &Path) -> PathBuf {
    let canonical = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let Ok(repo) = fastdiff_git::Repo::discover(dir) else { return canonical(dir) };
    let git_dir = repo.git_dir();
    // A linked worktree's git dir names the common one in its `commondir` file.
    let common = std::fs::read_to_string(git_dir.join("commondir"))
        .ok()
        .map(|c| git_dir.join(c.trim()))
        .unwrap_or(git_dir);
    canonical(&common)
}

/// The folder whose project a comparison from the command line belongs to: `-C`, else the
/// folder of the first compared path inside a git repository (`git difftool` puts one side in a
/// temp folder), else of the first one on disk, else `cwd`.
pub fn project_dir(args: &Args, cwd: &Path) -> PathBuf {
    if let Some(repo) = &args.repo {
        return cwd.join(repo);
    }
    let dirs: Vec<PathBuf> = args
        .paths
        .iter()
        .filter(|p| p.as_str() != "/dev/null")
        .map(|p| cwd.join(p))
        .filter(|p| p.exists())
        .map(|p| if p.is_dir() { p } else { p.parent().map_or(p.clone(), Path::to_path_buf) })
        .collect();
    let in_git = dirs.iter().find(|d| fastdiff_git::Repo::discover(d).is_ok());
    in_git.or(dirs.first()).cloned().unwrap_or_else(|| cwd.to_path_buf())
}

/// [`project_key`], remembered per folder.
fn project_of(dir: &Path, cx: &mut App) -> PathBuf {
    if let Some(p) = cx.try_global::<Mcp>().and_then(|m| m.projects.get(dir)) {
        return p.clone();
    }
    let project = project_key(dir);
    if cx.has_global::<Mcp>() {
        cx.update_global::<Mcp, _>(|m, _| m.projects.insert(dir.to_path_buf(), project.clone()));
    }
    project
}

/// The window for `project` (None: the active window, else any). A window registered without a
/// project serves every project.
fn window_for(project: Option<&Path>, cx: &mut App) -> Option<(AnyWindowHandle, gpui::Entity<Workspace>)> {
    let active = cx.active_window();
    let m = cx.try_global::<Mcp>()?;
    let alive = m.windows.iter().filter_map(|w| Some((w, w.ws.upgrade()?)));
    let fits: Vec<_> = alive.filter(|(w, _)| project.is_none() || w.project.is_none() || w.project.as_deref() == project).collect();
    let (w, ws) = fits.iter().find(|(w, _)| project.is_none() && Some(w.handle) == active).or(fits.first())?;
    Some((w.handle, ws.clone()))
}

/// Every window agents use.
fn all_windows(cx: &App) -> Vec<(AnyWindowHandle, gpui::Entity<Workspace>)> {
    cx.try_global::<Mcp>().map(|m| m.windows.iter().filter_map(|w| Some((w.handle, w.ws.upgrade()?))).collect()).unwrap_or_default()
}

/// Open a window for `project` with a start tab, for an agent or the command line.
fn open_project_window(
    request: Request,
    origin: Option<crate::config::Origin>,
    args: Args,
    project: Option<PathBuf>,
    cx: &mut App,
) -> anyhow::Result<(AnyWindowHandle, gpui::Entity<Workspace>)> {
    let (handle, ws) = crate::ui::open_window(request, origin, args, cx)?;
    register_workspace(handle, ws.downgrade(), project, cx);
    Ok((handle, ws))
}

/// Whether this fastdiff serves the local endpoint for `fastdiff --mcp`.
pub fn serves_local(cx: &App) -> bool {
    cx.try_global::<Mcp>().is_some_and(|m| m.local.is_some())
}

/// Every five seconds: take the local endpoint over when the fastdiff that had it ended, and
/// with `serve` (`fastdiff --serve`) end the process once it had no window and no agent
/// connected for [`IDLE_EXIT`].
pub fn keep_alive(serve: bool, cx: &mut App) {
    cx.spawn(async move |cx| {
        let mut idle_since: Option<std::time::Instant> = None;
        loop {
            cx.background_executor().timer(std::time::Duration::from_secs(5)).await;
            let quit = cx.update(|cx| {
                take_over_endpoint(cx);
                let connections = cx.try_global::<Mcp>().and_then(|m| m.local.as_ref()).map_or(0, ServerHandle::connections);
                if !serve || !cx.windows().is_empty() || connections > 0 {
                    idle_since = None;
                    return false;
                }
                idle_since.get_or_insert_with(std::time::Instant::now).elapsed() >= IDLE_EXIT
            });
            if quit {
                log::info!("fastdiff --serve: no window and no agent for {IDLE_EXIT:?}, ending");
                cx.update(|cx| cx.quit());
                break;
            }
        }
    })
    .detach();
}

/// Try the local endpoint again if another fastdiff had it: it may have ended.
fn take_over_endpoint(cx: &mut App) {
    if cx.try_global::<Mcp>().is_some_and(|m| m.local_taken && m.local.is_none()) {
        cx.update_global::<Mcp, _>(|m, _| m.local_key = None);
        sync(cx);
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
    let (calls, ended, opens, info) = {
        let m = cx.global::<Mcp>();
        (m.calls.clone(), m.ended.clone(), m.opens.clone(), m.info.clone())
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
        let mut taken = false;
        let (handle, status) = if stdio {
            let ep = fastdiff_mcp::default_local_endpoint();
            let path = ep.path().display().to_string();
            let session = Session::new(info, calls).with_ended(ended).with_open(opens);
            match fastdiff_mcp::serve_session(session, Transport::Local(ep)) {
                Ok(h) => (Some(h), format!("stdio: ready for fastdiff --mcp ({path})")),
                // Another fastdiff serves agents already; this one takes over when that one ends.
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                    taken = true;
                    (None, "stdio: served by another fastdiff window".into())
                }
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
            m.local_taken = taken;
        });
    }
}

fn resolve_addr(a: &str) -> Option<std::net::SocketAddr> {
    use std::net::ToSocketAddrs as _;
    a.parse().ok().or_else(|| a.to_socket_addrs().ok()?.next())
}

/// `fastdiff --mcp`: pass stdio to the running fastdiff's local socket, starting `fastdiff
/// --serve` (no window) if none runs.
pub fn bridge() -> std::process::ExitCode {
    let ep = fastdiff_mcp::default_local_endpoint();
    let start = || {
        if let Ok(exe) = std::env::current_exe() {
            let mut command = std::process::Command::new(exe);
            command
                .arg("--serve")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            // Its own process group: it serves other agents too and must outlive this one's.
            #[cfg(unix)]
            std::os::unix::process::CommandExt::process_group(&mut command, 0);
            if let Err(e) = command.spawn() {
                log::warn!("fastdiff --mcp: cannot start fastdiff --serve: {e}");
            }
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

/// `fastdiff a b` while another fastdiff serves the local endpoint: that one shows it in the
/// window of its project, and this waits until it is closed there (as `git difftool` expects).
/// False: nobody took it, show it here.
pub fn hand_over(args: &Args) -> bool {
    // Files only this process can read: process substitution (/dev/fd/63) and the like.
    if args.paths.iter().any(|p| (p.starts_with("/dev/") && p != "/dev/null") || p.starts_with("/proc/")) {
        return false;
    }
    let Ok(cwd) = std::env::current_dir() else { return false };
    let params = json!({
        "cwd": cwd,
        "paths": args.paths,
        "cached": args.cached,
        "repo": args.repo.as_ref().map(|r| cwd.join(r)),
        "labels": args.labels,
        "quick": args.quick,
        "ignore_all_space": args.ignore_all_space,
        "ignore_space_change": args.ignore_space_change,
    });
    match fastdiff_mcp::hand_over(&fastdiff_mcp::default_local_endpoint(), params) {
        Ok(Opened::Closed) => true,
        Ok(Opened::Refused(why)) => {
            log::info!("the running fastdiff did not take the comparison: {why}");
            false
        }
        Err(e) => {
            log::debug!("no running fastdiff to hand the comparison to: {e}");
            false
        }
    }
}

/// Show a comparison handed over from the command line in the window of its project, or a new
/// one. The request is kept until its tab closes, which ends the waiting command.
fn open_handed_over(request: OpenRequest, cx: &mut App) {
    let p = &request.params;
    let Some(cwd) = s(p, "cwd").map(PathBuf::from).filter(|c| c.is_absolute()) else {
        request.opened(Err("cwd is required".into()));
        return;
    };
    let args = Args {
        paths: strings(p, "paths").unwrap_or_default(),
        cached: b(p, "cached"),
        repo: s(p, "repo").map(PathBuf::from),
        labels: strings(p, "labels").unwrap_or_default(),
        quick: b(p, "quick"),
        ignore_all_space: b(p, "ignore_all_space"),
        ignore_space_change: b(p, "ignore_space_change"),
        ..Default::default()
    };
    let req = match cli::resolve_in(&args, &cwd) {
        Ok(r) => r,
        Err(e) => {
            request.opened(Err(format!("{e:#}")));
            return;
        }
    };
    let origin = (!matches!(req, Request::Start)).then(|| cli::origin_in(&args, &cwd));
    let project = project_of(&project_dir(&args, &cwd), cx);
    let shown = match window_for(Some(&project), cx) {
        Some((handle, ws)) => handle
            .update(cx, |_, window, cx| {
                let tab = ws.update(cx, |w, cx| {
                    let origin = origin?;
                    w.open_origin_request(req, origin, window, cx);
                    w.active_tab_id()
                });
                window.activate_window();
                (ws.clone(), tab)
            })
            .map_err(|e| format!("{e:#}")),
        None => open_project_window(req, origin, args, Some(project), cx)
            .map(|(handle, ws)| {
                let _ = handle.update(cx, |_, window, _| window.activate_window());
                let tab = ws.read(cx).active_tab_id().filter(|_| !ws.read(cx).active_is_start());
                (ws, tab)
            })
            .map_err(|e| format!("cannot open a window: {e:#}")),
    };
    match shown {
        Ok((ws, tab)) => {
            request.opened(Ok(json!({})));
            if let Some(tab) = tab {
                ws.update(cx, |w, _| w.hold_while_open(tab, Box::new(request)));
            }
        }
        Err(e) => request.opened(Err(e)),
    }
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

/// The comparison arguments of the review tools (no `files`: a review is of the whole comparison).
fn review_props() -> Map<String, Value> {
    let mut m = comparison_props();
    m.remove("files");
    m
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
            "set_status",
            "Say what you are working on",
            text::SET_STATUS,
            false,
            json!({"type": "object", "properties": {
                "message": {"type": "string", "description": "What you are doing, in a few words (\"Preparing a tour of main..feature\")."},
                "done": {"type": "boolean", "description": "Take your status away (also: an empty message)."},
                "author": {"type": "string", "description": "Your name, shown with the status (default: your client's name)."},
                "label": {"type": "string", "description": "A short name for your session, shown with your status and on your tabs (default: the name of your working directory)."}
            }}),
        ),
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
                    "max_bytes": {"type": "integer", "description": "Stop adding files after this much text (default 200000)."},
                    "reader": {"type": "string", "description": "Your name for review coverage (default: your client's name and session)."}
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
                    "side": {"type": "string", "enum": ["old", "new"]},
                    "review": {"type": "boolean", "description": "Turn review mode on for this comparison."},
                    "label": {"type": "string", "description": "A short name for your session, shown on your tabs (default: the name of your working directory)."}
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
            "open_window",
            "Open the window",
            text::OPEN_WINDOW,
            false,
            json!({"type": "object", "properties": {
                "cwd": {"type": "string", "description": "Absolute directory whose project's window to open, if you have no working directory of your own (HTTP)."}
            }}),
        ),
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
        tool("get_review", "Review state", text::GET_REVIEW, true, with(review_props(), json!({}), &[])),
        tool(
            "get_review_report",
            "Review report",
            text::GET_REVIEW_REPORT,
            true,
            with(
                review_props(),
                json!({
                    "excerpts": {"type": "boolean", "description": "The code under flags and notes."},
                    "agent_notes": {"type": "boolean", "description": "Include agents' notes (default true)."},
                    "open_only": {"type": "boolean", "description": "Only what is still open."}
                }),
                &[],
            ),
        ),
        tool(
            "set_review_guide",
            "Set a review guide",
            text::SET_REVIEW_GUIDE,
            false,
            with(
                review_props(),
                json!({
                    "intent": {"type": "string", "description": "What the change is for, in two or three sentences."},
                    "chapters": {"type": "array", "description": "In reading order.", "items": {
                        "type": "object",
                        "properties": {
                            "title": {"type": "string"},
                            "why": {"type": "string", "description": "Why it matters, what to look at."},
                            "places": {"type": "array", "items": {
                                "type": "object",
                                "properties": {
                                    "file": {"type": "string", "description": "Path in the comparison, or absolute."},
                                    "line": {"type": "integer", "minimum": 1, "description": "Without lines: the whole file."},
                                    "end_line": {"type": "integer", "minimum": 1},
                                    "side": {"type": "string", "enum": ["old", "new"], "description": "\"old\": lines of the old version (removed code)."}
                                },
                                "required": ["file"]
                            }}
                        },
                        "required": ["title", "places"]
                    }},
                    "expected": {"type": "array", "items": {"type": "string"}, "description": "Changes the user should find, one per item; put names in backticks."},
                    "author": {"type": "string", "description": "Your name, shown with the guide."}
                }),
                &["intent", "chapters"],
            ),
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
            name: "guide".into(),
            title: Some("Guide a review".into()),
            description: "Prepare your own change for the user's review: intent, chapters, open questions.".into(),
            arguments: vec![
                arg("cwd", "The repository or folder (absolute).", true),
                arg("what", "The change, like the fastdiff command line (default: the uncommitted changes).", false),
            ],
            render: Box::new(move |a| {
                let what = get(a, "what");
                text::PROMPT_GUIDE
                    .replace("{what}", if what.is_empty() { "the uncommitted changes" } else { &what })
                    .replace("{cwd}", &get(a, "cwd"))
            }),
        },
        Prompt {
            name: "catch_up".into(),
            title: Some("Catch up on a review".into()),
            description: "Explain what changed since the user's last review of a change.".into(),
            arguments: vec![
                arg("cwd", "The repository or folder (absolute).", true),
                arg("what", "The change, like the fastdiff command line (default: the uncommitted changes).", false),
            ],
            render: Box::new(move |a| {
                let what = get(a, "what");
                text::PROMPT_CATCH_UP
                    .replace("{what}", if what.is_empty() { "the uncommitted changes" } else { &what })
                    .replace("{cwd}", &get(a, "cwd"))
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

/// The `cwd` argument, else the caller's own working directory (`client`, see
/// [`Caller::default_cwd`]), else the window's.
fn cwd(args: &Value, client: Option<&Path>) -> PathBuf {
    s(args, "cwd")
        .map(PathBuf::from)
        .or_else(|| client.map(Path::to_path_buf))
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default())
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

/// A `fastdiff --mcp` connection ended: its agent works no more. Its tabs stay its own until a
/// new connection from the same working directory takes them over.
fn connection_ended(id: &str, cx: &mut App) {
    agent_status::clear(id, cx);
    for (_, ws) in all_windows(cx) {
        ws.update(cx, |w, _| w.connection_ended(id));
    }
}

/// Who makes a call: the agent's connection or session, its client's name and the working
/// directory its `fastdiff --mcp` bridge sent.
#[derive(Default)]
struct Caller {
    client: Option<String>,
    session: Option<String>,
    /// Only a hint: any process of the user can send one on the socket.
    cwd: Option<PathBuf>,
}

impl Caller {
    /// The key of the agent's status: its connection or session, else its client's name.
    fn key(&self) -> String {
        self.owner().unwrap_or_else(|| "agent".into())
    }

    /// The owner of the tabs the agent opens: its connection or session, else its client's
    /// name. None for a call without a client (in-process): it sees and uses every tab.
    fn owner(&self) -> Option<String> {
        self.session.clone().or_else(|| self.client.clone())
    }

    /// The client's working directory as the default `cwd`: only an absolute path to a folder
    /// that exists, like a `cwd` argument has to be to be of use.
    fn default_cwd(&self) -> Option<PathBuf> {
        self.cwd.clone().filter(|d| d.is_absolute() && d.is_dir())
    }

    /// The project whose window the agent uses: that of its working directory, else of the
    /// call's `cwd` (HTTP clients have no working directory of their own). None: any window.
    fn project(&self, args: &Value, cx: &mut App) -> Option<PathBuf> {
        let dir = self.default_cwd().or_else(|| s(args, "cwd").map(PathBuf::from).filter(|d| d.is_absolute() && d.is_dir()))?;
        Some(project_of(&dir, cx))
    }

    /// Tell the window who calls: its label (the `label` argument of `show_diff` and
    /// `set_status`, else its folder's name) and its folder, where a new connection takes over
    /// the tabs of an ended one.
    fn register(&self, args: &Value, name: &str, cx: &mut App) {
        let Some(owner) = self.owner() else { return };
        let label = matches!(name, "show_diff" | "set_status").then(|| s(args, "label")).flatten();
        let (cwd, client) = (self.default_cwd(), self.client.clone());
        let project = self.project(args, cx);
        in_window(cx, project.as_deref(), |ws, _, cx| {
            ws.update(cx, |w, cx| w.register_client(&owner, client, cwd, label, cx));
            Ok(())
        });
    }
}

/// The tools that bring up an agent's result: they end its "working" status.
fn shows_result(name: &str) -> bool {
    matches!(name, "show_diff" | "show_file" | "goto" | "show_tour" | "set_review_guide")
}

/// After a call: a result the agent showed ends its status.
fn after_call(name: &str, result: &Result<ToolResult, String>, key: &str, cx: &mut App) {
    if shows_result(name) && matches!(result, Ok(ToolResult::Ok(_) | ToolResult::Json(_))) {
        agent_status::clear(key, cx);
    }
}

fn handle(call: ToolCall, cx: &mut App) {
    let args = call.arguments.clone();
    let caller = Caller { client: call.client.clone(), session: call.session.clone(), cwd: call.client_cwd.clone() };
    let key = caller.key();
    agent_status::touch(&key, cx);
    caller.register(&args, &call.name, cx);
    match call.name.as_str() {
        name @ ("diff" | "get_review" | "get_review_report" | "set_review_guide") => {
            let name = name.to_string();
            let who = Who::of(&args, call.client.as_deref(), call.session.as_deref());
            let store = annotations::store(cx);
            let client_cwd = caller.default_cwd();
            flush_reviews(cx);
            // Off the UI thread: a large comparison takes a while.
            let task = cx.background_executor().spawn({
                let name = name.clone();
                async move { review_tool(&name, &args, store.as_deref(), &who, client_cwd.as_deref()) }
            });
            cx.spawn(async move |cx| {
                let result = task.await;
                cx.update(|cx| after_call(&name, &result, &key, cx));
                call.reply(result.unwrap_or_else(ToolResult::Err));
            })
            .detach();
        }
        name => {
            let result = call_tool_as(name, &args, &caller, cx);
            call.reply(result.unwrap_or_else(ToolResult::Err));
        }
    }
}

/// Call a tool on the UI thread (the review tools and `diff` block it; `handle` runs those in
/// the background), as an agent without a connection.
#[cfg(test)]
pub(crate) fn call_tool(name: &str, args: &Value, cx: &mut App) -> Result<ToolResult, String> {
    call_tool_as(name, args, &Caller::default(), cx)
}

/// Call a tool as the agent of connection `session`, whose bridge runs in `client_cwd` (in tests).
#[cfg(test)]
pub(crate) fn call_tool_for(name: &str, args: &Value, session: &str, client_cwd: Option<&Path>, cx: &mut App) -> Result<ToolResult, String> {
    let caller = Caller { client: Some("test-agent".into()), session: Some(session.into()), cwd: client_cwd.map(Path::to_path_buf) };
    // As in `handle`: the window learns who calls first.
    caller.register(args, name, cx);
    call_tool_as(name, args, &caller, cx)
}

/// A connection ended (in tests).
#[cfg(test)]
pub(crate) fn end_connection(session: &str, cx: &mut App) {
    connection_ended(session, cx);
}

fn call_tool_as(name: &str, args: &Value, caller: &Caller, cx: &mut App) -> Result<ToolResult, String> {
    if name == "set_status" {
        return Ok(set_status(args, caller, cx));
    }
    let result = call_tool_inner(name, args, caller, cx);
    after_call(name, &result, &caller.key(), cx);
    result
}

/// `set_status`: show what the agent is doing, or take it away.
fn set_status(args: &Value, caller: &Caller, cx: &mut App) -> ToolResult {
    let key = caller.key();
    let message = s(args, "message").map(|m| m.trim().to_string()).unwrap_or_default();
    if b(args, "done") || message.is_empty() {
        agent_status::clear(&key, cx);
        return ToolResult::Ok("Status cleared.".into());
    }
    let agent = Who::of(args, caller.client.as_deref(), caller.session.as_deref()).author;
    let project = caller.project(args, cx);
    let label = in_window(cx, project.as_deref(), |ws, _, cx| Ok(ws.read(cx).client_label(&key))).and_then(Result::ok).flatten();
    agent_status::set(&key, &agent, label.as_deref(), &message, cx);
    ToolResult::Ok(format!(
        "fastdiff shows \"{agent} is working: {message}\". It goes away when you show your result \
         (show_diff, show_file, goto, show_tour, set_review_guide) or call set_status with done: true."
    ))
}

fn call_tool_inner(name: &str, args: &Value, caller: &Caller, cx: &mut App) -> Result<ToolResult, String> {
    let args = args.clone();
    let client_cwd = caller.default_cwd();
    if matches!(name, "diff" | "get_review" | "get_review_report" | "set_review_guide") {
        flush_reviews(cx);
        return review_tool(name, &args, annotations::store(cx).as_deref(), &Who::of(&args, None, None), client_cwd.as_deref());
    }
    // Each project has its window. The tools that show something open it when it is missing,
    // and close it again if they fail.
    let project = caller.project(&args, cx);
    let mut opened = None;
    if opens_window(name, &args) && window_for(project.as_deref(), cx).is_none() {
        let (handle, _) = open_project_window(Request::Start, None, Args::default(), project.clone(), cx)
            .map_err(|e| format!("cannot open a window: {e:#}"))?;
        opened = Some(handle);
        caller.register(&args, name, cx);
    }
    if name == "open_window" {
        let shown = in_window(cx, project.as_deref(), |_, window, _| {
            window.activate_window();
            Ok(())
        });
        let what = project.as_ref().map(|p| format!(" for {}", p.display())).unwrap_or_default();
        return match (shown, opened) {
            (Some(Ok(())), Some(_)) => Ok(ToolResult::Ok(format!("Opened a fastdiff window{what}."))),
            (Some(Ok(())), None) => Ok(ToolResult::Ok(format!("The fastdiff window{what} is open; it is in front now."))),
            _ => Err("cannot open a window".into()),
        };
    }
    // The tools that show something work on the caller's own tabs and the user's.
    let result = in_window(cx, project.as_deref(), |ws, window, cx| {
        ws.update(cx, |w, _| w.begin_call(caller.owner()));
        let result = ui_tool(name, &args, client_cwd.as_deref(), ws, window, cx);
        ws.update(cx, |w, _| w.end_call());
        result
    });
    if let (Some(handle), Some(Err(e))) = (opened, &result)
        && !e.is_empty()
    {
        let _ = handle.update(cx, |_, window, _| window.remove_window());
    }
    match result {
        Some(Err(e)) if e.is_empty() => annotation_call(name, &args, client_cwd.as_deref(), cx),
        Some(r) => r,
        None if name == "get_view" => Ok(ToolResult::Json(json!({
            "window": false,
            "tabs": [],
            "message": "No fastdiff window is open for this project. show_diff, show_file, goto, show_tour and open_window open one.",
        }))),
        None if matches!(name, "show_diff" | "show_file" | "show_tour" | "goto") => Err("No fastdiff window is open.".into()),
        None => annotation_call(name, &args, client_cwd.as_deref(), cx),
    }
}

/// Whether tool `name` opens its project's window when there is none: those that show
/// something, `goto` only with exactly one target.
fn opens_window(name: &str, args: &Value) -> bool {
    match name {
        "show_diff" | "show_file" | "show_tour" | "open_window" => true,
        "goto" => ["file", "annotation", "bookmark"].iter().filter(|k| args.get(**k).is_some()).count() == 1,
        _ => false,
    }
}

/// The tools that need the window; an empty error for the others.
fn ui_tool(
    name: &str,
    args: &Value,
    client_cwd: Option<&Path>,
    ws: &gpui::Entity<Workspace>,
    window: &mut gpui::Window,
    cx: &mut App,
) -> Result<ToolResult, String> {
    match name {
        "show_diff" => show_diff(args, client_cwd, ws, window, cx),
        "show_file" => {
            let file = s(args, "file").ok_or("file is required")?;
            let path = abs(&file, &cwd(args, client_cwd));
            if !path.is_file() {
                return Err(format!("no such file: {}", path.display()));
            }
            ws.update(cx, |w, cx| w.show_file(&path, u(args, "line").map(|l| l.saturating_sub(1)), window, cx));
            window.activate_window();
            Ok(ToolResult::Ok(format!("Showing {}", path.display())))
        }
        "get_view" => {
            let mut v = ws.read(cx).view_info(cx);
            v["review"] = review_view(ws, cx);
            Ok(ToolResult::Json(v))
        }
        "goto" => goto(args, client_cwd, ws, window, cx),
        "show_tour" => {
            let topic = s(args, "topic").ok_or("topic is required")?;
            let root = args.get("cwd").map(|_| annotations::project_root(&cwd(args, None)));
            let shown = ws.update(cx, |w, cx| {
                w.focus_target(window, cx);
                w.start_tour(&topic, root, u(args, "step"), window, cx)
            });
            window.activate_window();
            match shown {
                Some((i, n, false)) => Ok(ToolResult::Ok(format!("Showing step {i} of {n} of the tour {topic}."))),
                Some((i, n, true)) => Ok(ToolResult::Ok(format!(
                    "Showing step {i} of {n} of the tour {topic}. Its tab had a tour of another session, which this one replaced."
                ))),
                None => Err(format!("the topic {topic} has no notes with steps; add them with tour: true")),
            }
        }
        _ => Err(String::new()),
    }
}

/// Run `f` with the workspace of `project` (see [`window_for`]) and its window; None without one.
fn in_window<R>(
    cx: &mut App,
    project: Option<&Path>,
    f: impl FnOnce(&gpui::Entity<Workspace>, &mut gpui::Window, &mut App) -> Result<R, String>,
) -> Option<Result<R, String>> {
    let (handle, ws) = window_for(project, cx)?;
    handle.update(cx, |_, window, cx| f(&ws, window, cx)).ok()
}

fn show_diff(args: &Value, client_cwd: Option<&Path>, ws: &gpui::Entity<Workspace>, window: &mut gpui::Window, cx: &mut App) -> Result<ToolResult, String> {
    let cwd = cwd(args, client_cwd);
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
    let review = b(args, "review");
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
    if review && let Some(r) = ws.read(cx).active_review(cx) {
        if !r.read(cx).mode() {
            r.update(cx, |r, cx| r.set_mode(true, cx));
        }
        note.push_str(" in review mode");
    }
    window.activate_window();
    let title = ws.read(cx).active_title();
    Ok(ToolResult::Ok(format!("Showing {title}{note}")))
}

/// Review mode and coverage of the caller's target comparison, for `get_view`.
fn review_view(ws: &gpui::Entity<Workspace>, cx: &mut App) -> Value {
    let Some(r) = ws.read(cx).target_review(cx) else { return Value::Null };
    let (mode, analyzed) = (r.read(cx).mode(), r.read(cx).analysis.is_some());
    let mut v = json!({ "mode": mode, "comparison": r.read(cx).label });
    if mode && !analyzed {
        v["analyzing"] = json!(true);
    } else if mode {
        let total = r.update(cx, |r, _| r.total());
        let rv = r.read(cx);
        let others: Vec<Value> = rv.other_readers(cx).into_iter().map(|(n, s)| json!({ "reader": n, "read_percent": s.percent() })).collect();
        v["read_percent"] = json!(total.percent());
        v["flags"] = json!(rv.flags.len());
        v["other_readers"] = json!(others);
    }
    v
}

/// Write the reading credit the open comparisons hold, so the review tools see it.
fn flush_reviews(cx: &mut App) {
    for r in crate::ui::review::all(cx) {
        r.update(cx, |r, cx| r.flush(cx));
    }
}

/// Who calls a review tool: the reader for coverage, the author of a guide. Never the user.
struct Who {
    reader: String,
    author: String,
}

impl Who {
    /// From the `reader` / `author` argument, else the client's name (and, for the reader, its
    /// session, so two sessions of one client count apart), else "agent".
    fn of(args: &Value, client: Option<&str>, session: Option<&str>) -> Who {
        let not_you = |v: String| (!v.eq_ignore_ascii_case(YOU)).then_some(v);
        let name = client.map(str::trim).filter(|c| !c.is_empty() && !c.eq_ignore_ascii_case(YOU)).unwrap_or("agent");
        let reader = s(args, "reader").and_then(not_you).unwrap_or_else(|| match session {
            Some(id) => format!("{name} ({})", id.chars().take(8).collect::<String>()),
            None => name.to_string(),
        });
        let author = s(args, "author").and_then(not_you).unwrap_or_else(|| name.to_string());
        Who { reader, author }
    }
}

/// `diff` and the review tools: no window needed.
fn review_tool(name: &str, args: &Value, store: Option<&Store>, who: &Who, client_cwd: Option<&Path>) -> Result<ToolResult, String> {
    let err = |e: anyhow::Error| format!("{e:#}");
    let cwd = cwd(args, client_cwd);
    if name == "diff" {
        let q = DiffQuery {
            paths: strings(args, "paths").unwrap_or_default(),
            cwd: cwd.clone(),
            cached: b(args, "cached"),
            repo: s(args, "repo").map(PathBuf::from),
            files: strings(args, "files"),
            context: u(args, "context").unwrap_or(3),
            stat_only: b(args, "stat"),
            ignore_whitespace: b(args, "ignore_whitespace"),
            max_bytes: u(args, "max_bytes").map_or(200_000, |v| v as usize),
        };
        let (text, read) = textdiff::diff_read(&q).map_err(err)?;
        // What the agent was given counts as read by it, in the comparison's review.
        if let Some(store) = store.filter(|_| !read.is_empty()) {
            let (key, label) = crate::ui::review::comparison_key(Some(&cli::origin_in(&q.args(), &cwd)), "");
            if let Err(e) = headless_review::credit_reader(store, &key, &label, &read, &q.options(), &who.reader) {
                log::warn!("review coverage for {}: {e:#}", who.reader);
            }
        }
        return Ok(ToolResult::Ok(text));
    }
    let cmp = Comparison::resolve(&comparison_args(args), &cwd, Default::default()).map_err(err)?;
    let a = cmp.analyze();
    match name {
        "get_review" => Ok(ToolResult::Json(headless_review::review_json(&cmp, &a, store))),
        "get_review_report" => {
            let options = fastdiff_review::report::Options {
                excerpts: b(args, "excerpts"),
                agent_notes: args.get("agent_notes").and_then(Value::as_bool).unwrap_or(true),
                open_only: b(args, "open_only"),
            };
            Ok(ToolResult::Ok(headless_review::report_markdown(&cmp, &a, store, options)))
        }
        "set_review_guide" => {
            let store = store.ok_or("the annotation database is not available")?;
            let guide = guide_arg(args, &cmp, &cwd)?;
            headless_review::set_guide(store, &cmp, &a, &who.author, &guide).map(ToolResult::Json).map_err(err)
        }
        _ => Err(format!("unknown tool {name}")),
    }
}

/// The guide of a `set_review_guide` call, with its files as paths in the comparison.
fn guide_arg(args: &Value, cmp: &Comparison, cwd: &Path) -> Result<fastdiff_review::guide::Guide, String> {
    use fastdiff_review::guide::{Chapter, Guide, Place};
    let chapters = args.get("chapters").and_then(Value::as_array).ok_or("chapters is required")?;
    let mut out = Vec::new();
    for c in chapters {
        let title = s(c, "title").ok_or("every chapter needs a title")?;
        let mut places = Vec::new();
        for p in c.get("places").and_then(Value::as_array).into_iter().flatten() {
            let file = s(p, "file").ok_or("every place needs a file")?;
            let side = match s(p, "side").as_deref() {
                None | Some("new") => fastdiff_review::Side::New,
                Some("old") => fastdiff_review::Side::Old,
                Some(other) => return Err(format!("unknown side {other:?} (expected old or new)")),
            };
            places.push(Place { file: cmp.path_in(&file, cwd), line: u(p, "line"), end_line: u(p, "end_line"), side });
        }
        out.push(Chapter { title, why: s(c, "why").unwrap_or_default(), places });
    }
    Ok(Guide { intent: s(args, "intent").unwrap_or_default(), chapters: out, expected: strings(args, "expected").unwrap_or_default() })
}

/// `goto`: exactly one of file (+ line, side), annotation or bookmark.
fn goto(args: &Value, client_cwd: Option<&Path>, ws: &gpui::Entity<Workspace>, window: &mut gpui::Window, cx: &mut App) -> Result<ToolResult, String> {
    let new_tab = b(args, "new_tab");
    let given = [args.get("file").is_some(), args.get("annotation").is_some(), args.get("bookmark").is_some()];
    if given.iter().filter(|&&g| g).count() != 1 {
        return Err("give exactly one of file, annotation, bookmark".into());
    }
    // Its own tab (or the user's) first, never one of another client.
    ws.update(cx, |w, cx| w.focus_target(window, cx));
    let shown = if let Some(file) = s(args, "file") {
        let path = abs(&file, &cwd(args, client_cwd));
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
        // Only the bookmarks get_view shows this caller.
        let all: Vec<_> = state::bookmarks(cx).iter().filter(|b| ws.read(cx).bookmark_visible(b, cx)).cloned().collect();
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

fn annotation_call(name: &str, args: &Value, client_cwd: Option<&Path>, cx: &mut App) -> Result<ToolResult, String> {
    let store = annotations::store(cx).ok_or("the annotation database is not available")?;
    let cwd = cwd(args, client_cwd);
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
            // Until the tool takes a comparison: the uncommitted changes where the agent works.
            let (key, label) = crate::ui::review::comparison_key(Some(&cli::origin_in(&Args::default(), &cwd)), "");
            let comparison = store.comparison(&key, &label).map_err(err)?.id;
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
                        comparison: comparison.clone(),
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
    use crate::test_util::TestDir;

    #[test]
    fn tools_and_prompts() {
        let info = server_info();
        let names: Vec<_> = info.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "set_status",
                "diff",
                "show_diff",
                "show_file",
                "get_view",
                "open_window",
                "goto",
                "show_tour",
                "add_annotations",
                "list_annotations",
                "update_annotation",
                "delete_annotations",
                "get_review",
                "get_review_report",
                "set_review_guide"
            ]
        );
        let names: Vec<_> = info.prompts.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["review", "explain", "guide", "catch_up", "tour"]);
        for p in &info.prompts {
            let mut a = Map::new();
            a.insert("cwd".into(), json!("/src/x"));
            a.insert("file".into(), json!("a.rs"));
            let t = (p.render)(&a);
            assert!(!t.contains('{') && !t.contains("show_buffer"), "{}: {t}", p.name);
            assert!(t.contains("`set_status`"), "{}: {t}", p.name);
        }
        let review = info.prompts.iter().find(|p| p.name == "review").unwrap();
        let mut a = Map::new();
        a.insert("cwd".into(), json!("/src/x"));
        let t = (review.render)(&a);
        assert!(t.contains("the uncommitted changes in the repository or folder /src/x"), "{t}");
        assert!(!t.contains('{'), "{t}");
    }

    #[test]
    fn who_reads() {
        let w = Who::of(&json!({}), Some("claude-code"), Some("3f2a9c1b77aa"));
        assert_eq!((w.reader.as_str(), w.author.as_str()), ("claude-code (3f2a9c1b)", "claude-code"));
        let w = Who::of(&json!({ "reader": "You", "author": "you" }), None, None);
        assert_eq!((w.reader.as_str(), w.author.as_str()), ("agent", "agent"), "agents can't act as the user");
        let w = Who::of(&json!({ "reader": "rev-bot" }), Some("x"), Some("1"));
        assert_eq!(w.reader, "rev-bot");
    }

    /// A workspace in a test window, for tools that need one.
    fn workspace(cx: &mut gpui::TestAppContext) -> (gpui::Entity<Workspace>, &mut gpui::VisualTestContext) {
        use gpui::AppContext as _;
        crate::ui::test_app(cx, |_| {});
        let slot = std::rc::Rc::new(std::cell::RefCell::new(None));
        let s2 = slot.clone();
        let (_, cx) = cx.add_window_view(move |window, cx| {
            let ws = cx.new(|cx| Workspace::new(Request::Start, None, Args::default(), window, cx));
            *s2.borrow_mut() = Some(ws.clone());
            register_workspace(window.window_handle(), ws.downgrade(), None, cx);
            gpui_component::Root::new(ws, window, cx)
        });
        let ws = slot.borrow_mut().take().unwrap();
        (ws, cx)
    }

    /// Two git repositories (the first with a linked worktree) and a plain folder, each with a
    /// file `f.txt`: (repo, its worktree, other repo, folder).
    fn projects(dir: &Path) -> [PathBuf; 4] {
        let git = |at: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(at)
                .args(args)
                .env("GIT_AUTHOR_NAME", "T")
                .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
                .env("GIT_COMMITTER_NAME", "T")
                .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        let [repo, worktree, other, folder] = ["repo", "repo-wt", "other", "folder"].map(|n| dir.join(n));
        for d in [&repo, &other, &folder] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(d.join("f.txt"), "one\n").unwrap();
        }
        for r in [&repo, &other] {
            git(r, &["init", "-q", "-b", "main"]);
            git(r, &["add", "."]);
            git(r, &["commit", "-q", "-m", "base"]);
        }
        git(&repo, &["worktree", "add", "-q", "-b", "side", worktree.to_str().unwrap()]);
        [repo, worktree, other, folder]
    }

    #[test]
    fn worktrees_share_a_project() {
        let dir = TestDir::new("fastdiff-mcp-project-");
        let [repo, worktree, other, folder] = projects(&dir);
        assert_eq!(project_key(&repo), project_key(&worktree));
        assert_ne!(project_key(&repo), project_key(&other));
        assert_eq!(project_key(&folder), folder.canonicalize().unwrap());
        // From the command line: the compared files decide, a file in git first.
        let args = |paths: &[&Path]| Args { paths: paths.iter().map(|p| p.display().to_string()).collect(), ..Default::default() };
        assert_eq!(project_dir(&args(&[&folder.join("f.txt"), &other.join("f.txt")]), &dir), other);
        assert_eq!(project_dir(&args(&[&folder.join("f.txt"), &folder.join("f.txt")]), &dir), folder);
        assert_eq!(project_dir(&Args { paths: vec!["main..side".into()], ..Default::default() }, &repo), repo);
        assert_eq!(project_dir(&Args { repo: Some("other".into()), ..Default::default() }, &dir), other);
    }

    /// Without a window the tools that need none work; the others open the window of the
    /// caller's project, and sessions of one project share it.
    #[gpui::test]
    fn one_window_per_project(cx: &mut gpui::TestAppContext) {
        crate::ui::test_app(cx, |_| {});
        let dir = TestDir::new("fastdiff-mcp-windows-");
        let [repo, worktree, other, folder] = projects(&dir);
        let call = |cx: &mut gpui::TestAppContext, session: &str, cwd: &Path, name: &str, args: Value| {
            let r = cx.update(|cx| call_tool_for(name, &args, session, Some(cwd), cx));
            cx.run_until_parked();
            r.map(|r| match r {
                ToolResult::Ok(t) => Value::String(t),
                ToolResult::Json(v) => v,
                ToolResult::Err(e) => panic!("{name}: {e}"),
            })
        };
        let windows = |cx: &mut gpui::TestAppContext| cx.update(|cx| cx.windows().len());

        let view = call(cx, "s1", &repo, "get_view", json!({})).unwrap();
        assert_eq!(view["window"], false, "{view}");
        call(cx, "s1", &repo, "add_annotations", json!({ "notes": [{ "file": "f.txt", "line": 1, "body": "x" }] })).unwrap();
        call(cx, "s1", &repo, "list_annotations", json!({})).unwrap();
        assert_eq!(windows(cx), 0, "reading and annotating need no window");

        call(cx, "s1", &repo, "show_file", json!({ "file": "f.txt" })).unwrap();
        assert_eq!(windows(cx), 1);
        let view = call(cx, "s1", &repo, "get_view", json!({})).unwrap();
        assert_eq!(view["tabs"].as_array().map(Vec::len), Some(1), "{view}");
        // Another session in a worktree of the same repository: the same window.
        let r = call(cx, "s2", &worktree, "open_window", json!({})).unwrap();
        assert!(r.as_str().unwrap().contains("is open"), "{r}");
        call(cx, "s2", &worktree, "show_file", json!({ "file": "f.txt" })).unwrap();
        assert_eq!(windows(cx), 1);
        // Another repository: a window of its own.
        let r = call(cx, "s3", &other, "open_window", json!({})).unwrap();
        assert!(r.as_str().unwrap().starts_with("Opened"), "{r}");
        assert_eq!(windows(cx), 2);
        let view = call(cx, "s3", &other, "get_view", json!({})).unwrap();
        assert_eq!(view["tabs"][0]["title"], "New comparison", "{view}");
        // A show that fails closes the window it opened.
        assert!(call(cx, "s4", &folder, "show_tour", json!({ "topic": "none" })).is_err());
        assert_eq!(windows(cx), 2);
        assert!(call(cx, "s4", &folder, "goto", json!({})).is_err());
        assert_eq!(windows(cx), 2, "goto without a target opens nothing");
        call(cx, "s4", &folder, "show_diff", json!({ "paths": ["f.txt", "f.txt"] })).unwrap();
        assert_eq!(windows(cx), 3);
        // A closed window is opened again.
        let handle = cx.update(|cx| window_for(Some(&project_key(&other)), cx).unwrap().0);
        cx.update(|cx| handle.update(cx, |_, window, _| window.remove_window()).unwrap());
        cx.run_until_parked();
        assert_eq!(windows(cx), 2);
        assert_eq!(call(cx, "s3", &other, "get_view", json!({})).unwrap()["window"], false);
        call(cx, "s3", &other, "show_file", json!({ "file": "f.txt" })).unwrap();
        assert_eq!(windows(cx), 3);
    }

    /// `fastdiff a b` with a fastdiff running: it shows the comparison in the window of its
    /// project, and the command ends when that window (or tab) closes.
    #[gpui::test]
    fn comparisons_handed_over(cx: &mut gpui::TestAppContext) {
        crate::ui::test_app(cx, |_| {});
        cx.executor().allow_parking();
        let dir = TestDir::new("fastdiff-mcp-handover-");
        let [repo, _, _, _] = projects(&dir);
        std::fs::write(repo.join("g.txt"), "two\n").unwrap();
        let ep = fastdiff_mcp::LocalEndpoint::new(dir.join("mcp.sock"));
        let (info, calls, opens) = cx.update(|cx| {
            let m = cx.global::<Mcp>();
            (m.info.clone(), m.calls.clone(), m.opens.clone())
        });
        let _server = fastdiff_mcp::serve_session(Session::new(info, calls).with_open(opens), Transport::Local(ep.clone())).unwrap();
        let hand_over = |paths: [&'static str; 2]| {
            let (ep, cwd) = (ep.clone(), repo.clone());
            std::thread::spawn(move || fastdiff_mcp::hand_over(&ep, json!({ "cwd": cwd, "paths": paths })))
        };
        let wait = |cx: &mut gpui::TestAppContext, until: &dyn Fn(&mut App) -> bool| {
            for _ in 0..500 {
                cx.run_until_parked();
                if cx.update(until) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            panic!("timed out");
        };
        let first = hand_over(["f.txt", "g.txt"]);
        wait(cx, &|cx| cx.windows().len() == 1);
        let second = hand_over(["g.txt", "f.txt"]);
        wait(cx, &|cx| window_for(None, cx).is_some_and(|(_, ws)| ws.read(cx).active_title().starts_with("g.txt")));
        assert_eq!(cx.update(|cx| cx.windows().len()), 1, "the same project: the same window");
        assert!(!first.is_finished() && !second.is_finished(), "both wait for their tabs");
        let handle = cx.update(|cx| window_for(None, cx).unwrap().0);
        cx.update(|cx| handle.update(cx, |_, window, _| window.remove_window()).unwrap());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !(first.is_finished() && second.is_finished()) && std::time::Instant::now() < deadline {
            cx.run_until_parked();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(first.is_finished() && second.is_finished(), "closing the window ends both commands");
        assert_eq!(first.join().unwrap().unwrap(), Opened::Closed);
        assert_eq!(second.join().unwrap().unwrap(), Opened::Closed);
    }

    #[gpui::test]
    fn agent_status(cx: &mut gpui::TestAppContext) {
        let (_ws, cx) = workspace(cx);
        let dir = TestDir::new("fastdiff-mcp-status-");
        for side in ["a", "b"] {
            std::fs::create_dir_all(dir.join(side)).unwrap();
            std::fs::write(dir.join(side).join("x.rs"), format!("{side}\n")).unwrap();
        }
        let agent = |session: &str| Caller { client: Some("claude-code".into()), session: Some(session.into()), cwd: None };
        let call = |cx: &mut gpui::VisualTestContext, name: &str, args: Value, caller: &Caller| {
            let r = std::ops::DerefMut::deref_mut(cx).update(|cx| call_tool_as(name, &args, caller, cx));
            cx.run_until_parked();
            match r {
                Ok(ToolResult::Ok(t)) => t,
                Ok(ToolResult::Json(v)) => v.to_string(),
                Ok(ToolResult::Err(e)) | Err(e) => panic!("{name}: {e}"),
            }
        };
        let shown = |cx: &mut gpui::VisualTestContext| {
            cx.update(|_, cx| {
                cx.global::<agent_status::Statuses>().list().iter().map(|s| format!("{}: {}: {}", s.key, s.agent, s.message)).collect::<Vec<_>>()
            })
        };
        // Two agents; a new message replaces the old one.
        let r = call(cx, "set_status", json!({ "message": "Reading" }), &agent("c1"));
        assert!(r.contains("claude-code is working: Reading"), "{r}");
        call(cx, "set_status", json!({ "message": "Preparing a tour", "author": "bot" }), &agent("c2"));
        call(cx, "set_status", json!({ "message": "Writing notes" }), &agent("c1"));
        assert_eq!(shown(cx), ["c1: claude-code: Writing notes", "c2: bot: Preparing a tour"]);
        // Reading tools leave it; showing the result takes it away, for that agent only.
        call(cx, "get_view", json!({}), &agent("c1"));
        assert_eq!(shown(cx).len(), 2);
        call(cx, "show_diff", json!({ "cwd": &*dir, "paths": ["a", "b"] }), &agent("c1"));
        assert_eq!(shown(cx), ["c2: bot: Preparing a tour"]);
        // A failed show leaves it.
        assert!(std::ops::DerefMut::deref_mut(cx).update(|cx| call_tool_as("show_file", &json!({ "file": "/no/such" }), &agent("c2"), cx)).is_err());
        assert_eq!(shown(cx).len(), 1);
        // done, an empty message and the end of the connection clear it.
        call(cx, "set_status", json!({ "done": true }), &agent("c2"));
        assert!(shown(cx).is_empty());
        call(cx, "set_status", json!({ "message": "x" }), &agent("c3"));
        assert_eq!(call(cx, "set_status", json!({ "message": "  " }), &agent("c3")), "Status cleared.");
        call(cx, "set_status", json!({ "message": "x" }), &agent("c4"));
        std::ops::DerefMut::deref_mut(cx).update(|cx| connection_ended("c4", cx));
        assert!(shown(cx).is_empty());
    }

    #[gpui::test]
    fn agents_and_the_review(cx: &mut gpui::TestAppContext) {
        let (ws, cx) = workspace(cx);
        let dir = TestDir::new("fastdiff-mcp-review-");
        let files = [("x.rs", "fn a() {\n    1\n}\n", "fn a() {\n    2\n}\n"), ("y.rs", "fn b() {}\n", "fn b() { 3 }\n")];
        for (path, old, new) in files {
            for (side, t) in [("a", old), ("b", new)] {
                std::fs::create_dir_all(dir.join(side)).unwrap();
                std::fs::write(dir.join(side).join(path), t).unwrap();
            }
        }
        let call = |cx: &mut gpui::VisualTestContext, name: &str, args: Value| {
            let r = std::ops::DerefMut::deref_mut(cx).update(|cx| call_tool(name, &args, cx));
            cx.run_until_parked();
            match r {
                Ok(ToolResult::Ok(t)) => Value::String(t),
                Ok(ToolResult::Json(v)) => v,
                Ok(ToolResult::Err(e)) | Err(e) => panic!("{name}: {e}"),
            }
        };
        let cmp = json!({ "cwd": &*dir, "paths": ["a", "b"] });
        let with = |extra: Value| {
            let mut v = cmp.clone();
            v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            v
        };
        // Before anything: no session, nothing read.
        let r = call(cx, "get_review", cmp.clone());
        assert_eq!(r["review_mode"], false);
        assert!(r["note"].as_str().unwrap().contains("never used"), "{r}");
        assert_eq!(r["unread"].as_array().unwrap().len(), 2);
        // show_diff with review: true turns review mode on.
        let shown = call(cx, "show_diff", with(json!({ "review": true })));
        assert!(shown.as_str().unwrap().ends_with("in review mode"), "{shown}");
        let review = cx.update(|_, cx| ws.read(cx).active_review(cx).unwrap());
        assert!(cx.update(|_, cx| review.read(cx).mode()));
        cx.executor().advance_clock(std::time::Duration::from_secs(1));
        cx.run_until_parked();
        let view = call(cx, "get_view", json!({}));
        assert_eq!(view["review"]["mode"], true, "{view}");
        // A diff of one file counts for the agent, for that file only; a stat counts nothing.
        call(cx, "diff", with(json!({ "stat": true, "reader": "test-agent" })));
        assert_eq!(call(cx, "get_review", cmp.clone())["coverage"].as_array().unwrap().len(), 1, "stat reads nothing");
        let d = call(cx, "diff", with(json!({ "files": ["x.rs"], "reader": "test-agent" })));
        assert!(d.as_str().unwrap().contains("+    2"), "{d}");
        let r = call(cx, "get_review", cmp.clone());
        let agent = &r["coverage"][1];
        assert_eq!(agent["reader"], "test-agent");
        assert!(agent["read_percent"].as_u64().unwrap() < 100 && agent["lines_not_read"] == 2, "{r}");
        assert!(r["coverage"][0]["read_percent"].as_u64().unwrap() < 100, "the agent's reading is not the user's: {r}");
        assert_eq!(r["review_mode"], true);
        call(cx, "diff", with(json!({ "reader": "test-agent" })));
        let r = call(cx, "get_review", cmp.clone());
        assert_eq!(r["coverage"][1]["read_percent"], 100, "{r}");
        // A guide: one chapter for x.rs; y.rs is unexplained, the expected item is missing.
        let g = call(cx, "set_review_guide", with(json!({
            "intent": "Numbers change.", "author": "test-agent",
            "chapters": [{ "title": "x", "why": "Where it starts.", "places": [{ "file": dir.join("b/x.rs"), "line": 2 }] }],
            "expected": ["a new `parse_config`"]
        })));
        assert_eq!(g["unexplained"][0]["file"], "y.rs", "{g}");
        assert_eq!(g["missing"][0], "a new `parse_config`");
        let r = call(cx, "get_review", cmp.clone());
        assert_eq!(r["guides"][0]["chapters"][0]["title"], "x", "{r}");
        // The report has the coverage of both readers and the chapter.
        let md = call(cx, "get_review_report", cmp.clone());
        let md = md.as_str().unwrap();
        assert!(md.contains("- Read by test-agent: 100 %"), "{md}");
        assert!(md.contains("## Intent and chapters (by test-agent)"), "{md}");
        assert!(md.contains("Not in any chapter:\n\n- `y.rs:1`"), "{md}");
    }
}
