//! The MCP server inside the app: starts and stops it from the settings and answers the tool
//! calls on the UI thread. Protocol and transports are in the `fastdiff-mcp` crate.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use fastdiff_annotations::review::YOU;
use fastdiff_annotations::{Annotation, Change, ComparisonKey, Filter, Kind, NewAnnotation, Side, Store, Worktree};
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
    /// The `label` each session gave (`show_diff`, `set_status`), by its key.
    labels: std::collections::HashMap<String, String>,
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
        labels: Default::default(),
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

/// How an annotation tool names its comparison (default: that of your tab in front).
fn note_scope_props(all: bool) -> Map<String, Value> {
    let id = if all {
        "The comparison id (from get_view or another tool's result), or \"all\" for every comparison. Default: the comparison of your tab in front, else the one paths name, else the uncommitted changes at cwd."
    } else {
        "The comparison id (from get_view or another tool's result). Default: the comparison of your tab in front, else the one paths name, else the uncommitted changes at cwd."
    };
    let v = json!({
        "comparison": {"type": "string", "description": id},
        "paths": {"type": "array", "items": {"type": "string"}, "description": "Name the comparison like the fastdiff command line instead of by id."},
        "cached": {"type": "boolean", "description": "With paths: HEAD against the index."},
        "repo": {"type": "string", "description": "With paths: the git repository, if not the one at cwd."}
    });
    v.as_object().cloned().unwrap_or_default()
}

fn comparison_props() -> Map<String, Value> {
    let v = json!({
        "comparison": {"type": "string", "description": "A comparison id (from get_view or another tool's result) instead of paths."},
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
                    "reader": {"type": "string", "description": "Your name for review coverage (default: your client's name and session label)."}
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
            with(
                note_scope_props(false),
                json!({
                    "notes": {"type": "array", "items": note},
                    "cwd": {"type": "string"},
                    "topic": {"type": "string"},
                    "author": {"type": "string", "description": "Your name, shown with the notes (default: your client's name and session label)."},
                    "tour": {"type": "boolean", "description": "Make the notes, in the order given, the steps of a tour of the topic (after its existing steps). Needs topic."}
                }),
                &["notes"],
            ),
        ),
        tool(
            "list_annotations",
            "List annotations",
            text::LIST_ANNOTATIONS,
            true,
            with(
                note_scope_props(true),
                json!({
                    "file": {"type": "string"}, "under": {"type": "string"}, "cwd": {"type": "string"},
                    "topic": {"type": "string"}, "author": {"type": "string"}, "include_resolved": {"type": "boolean"}
                }),
                &[],
            ),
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
                "step": {"type": "integer", "minimum": 0, "description": "New tour step; 0 takes the note out of the tour."},
                "author": {"type": "string", "description": "The author you act as (default: your client's name and session label)."},
                "force": {"type": "boolean", "description": "Change another agent's note. Notes by the user are never changed."}
            }, "required": ["id"]}),
        ),
        tool(
            "delete_annotations",
            "Delete annotations",
            text::DELETE_ANNOTATIONS,
            false,
            with(
                note_scope_props(true),
                json!({
                    "ids": {"type": "array", "items": {"type": "integer"}},
                    "topic": {"type": "string"}, "file": {"type": "string"}, "under": {"type": "string"},
                    "author": {"type": "string", "description": "Only notes by this author, who you act as (default: your client's name and session label)."},
                    "cwd": {"type": "string"},
                    "force": {"type": "boolean", "description": "Delete other agents' notes too. Notes by the user are never deleted."}
                }),
                &[],
            ),
        ),
        tool(
            "clear_annotations",
            "Clear your annotations",
            text::CLEAR_ANNOTATIONS,
            false,
            with(
                note_scope_props(false),
                json!({
                    "topic": {"type": "string", "description": "Only the notes of this topic."},
                    "author": {"type": "string", "description": "The author you act as (default: your client's name and session label)."},
                    "cwd": {"type": "string"}
                }),
                &[],
            ),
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
    if cx.has_global::<Mcp>() {
        cx.update_global::<Mcp, _>(|m, _| m.labels.remove(id));
    }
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
    /// the tabs of an ended one. The label is kept for the connection, so a window that opens
    /// later (after a `set_status` without one) gets it too.
    fn register(&self, args: &Value, name: &str, cx: &mut App) {
        let Some(owner) = self.owner() else { return };
        let given = matches!(name, "show_diff" | "set_status").then(|| s(args, "label")).flatten();
        if let Some(l) = given.as_deref().map(str::trim).filter(|l| !l.is_empty())
            && cx.has_global::<Mcp>()
        {
            let l: String = l.chars().take(40).collect();
            cx.update_global::<Mcp, _>(|m, _| m.labels.insert(owner.clone(), l));
        }
        let label = given.or_else(|| cx.try_global::<Mcp>()?.labels.get(&owner).cloned());
        let (cwd, client) = (self.default_cwd(), self.client.clone());
        let project = self.project(args, cx);
        in_window(cx, project.as_deref(), |ws, _, cx| {
            ws.update(cx, |w, cx| w.register_client(&owner, client, cwd, label, cx));
            Ok(())
        });
    }
}

impl Caller {
    /// The session id as agents and the user see it: `s-` and its first 6 characters.
    fn short_session(&self) -> Option<String> {
        self.session.as_deref().map(crate::ui::agent_status::short_session)
    }

    /// The client's name, "agent" without one; never the user's.
    fn client_name(&self) -> &str {
        self.client.as_deref().map(str::trim).filter(|c| !c.is_empty() && !c.eq_ignore_ascii_case(YOU)).unwrap_or("agent")
    }

    /// The name of the agent's project: the repository its working directory is in (all its
    /// worktrees count as one), else that folder. The project of its window, too.
    fn project_name(&self, cx: &App) -> Option<String> {
        let dir = self.default_cwd()?;
        let project = cx.try_global::<Mcp>().and_then(|m| m.projects.get(&dir).cloned()).unwrap_or_else(|| project_key(&dir));
        Some(fastdiff_annotations::project_name(&project))
    }

    /// Who the agent is across its sessions and connections: its client's name and its project
    /// (`claude-code (fastdiff)`). Its reader name in reviews and the default author of its
    /// notes, never the user's. A session label doesn't change it: that is for display only.
    fn identity(&self, cx: &App) -> String {
        let client = self.client_name();
        match self.project_name(cx) {
            Some(project) => format!("{client} ({project})"),
            None => client.to_string(),
        }
    }

    /// The author the call acts as: its `author` argument (never the user), else its identity.
    fn author(&self, args: &Value, cx: &App) -> String {
        s(args, "author").filter(|a| !a.trim().eq_ignore_ascii_case(YOU)).unwrap_or_else(|| self.identity(cx))
    }

    /// The authors whose notes are the caller's own: its `author` argument alone, else its
    /// identity and the names earlier versions gave its notes, the client's name and
    /// (before agents were named after their project) `client (label)` with the session's label
    /// or the name of its folder. The earlier names count only in the comparison the call works
    /// on ([`is_own`]).
    fn own_names(&self, args: &Value, cx: &App) -> Vec<String> {
        let me = self.author(args, cx);
        if s(args, "author").is_some_and(|a| a == me) {
            return vec![me];
        }
        let client = self.client_name();
        let given = self.owner().and_then(|o| cx.try_global::<Mcp>()?.labels.get(&o).cloned());
        let folder = self.default_cwd().and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()));
        let mut names = vec![me, client.to_string()];
        for label in [given, folder].into_iter().flatten() {
            let name = format!("{client} ({label})");
            if !names.contains(&name) {
                names.push(name);
            }
        }
        names
    }
}

/// The tools that change something: their results name the caller's session.
fn changes(name: &str) -> bool {
    matches!(
        name,
        "set_status" | "show_diff" | "show_file" | "goto" | "show_tour" | "open_window" | "get_view" | "add_annotations" | "update_annotation" | "delete_annotations" | "clear_annotations" | "set_review_guide"
    )
}

/// `result` with the comparison id and the session id: fields of a JSON object (a `comparison`
/// that held the label keeps it as `label`), or a last line of a text.
fn with_ids(result: ToolResult, comparison: Option<&str>, session: Option<&str>) -> ToolResult {
    match result {
        ToolResult::Json(Value::Object(mut o)) => {
            if let Some(c) = comparison
                && let Some(old) = o.insert("comparison".into(), json!(c))
                && old != json!(c)
            {
                o.entry("label").or_insert(old);
            }
            if let Some(id) = session {
                o.insert("session".into(), json!(id));
            }
            ToolResult::Json(Value::Object(o))
        }
        ToolResult::Ok(mut text) => {
            let ids: Vec<String> = [comparison.map(|c| format!("comparison {c}")), session.map(|id| format!("session {id}"))].into_iter().flatten().collect();
            if !ids.is_empty() {
                text.push_str(&format!("\n({})", ids.join(", ")));
            }
            ToolResult::Ok(text)
        }
        other => other,
    }
}

/// Whether a call names its comparison by `paths`, `cached` or `repo`.
fn names_comparison(args: &Value) -> bool {
    ["paths", "cached", "repo"].iter().any(|k| args.get(*k).is_some_and(|v| !v.is_null()))
}

/// The comparison of the caller's tab in front (its own or the user's): its key and label.
fn tab_comparison(caller: &Caller, project: Option<&Path>, cx: &mut App) -> Option<(ComparisonKey, String)> {
    let owner = caller.owner();
    in_window(cx, project, |ws, _, cx| {
        let review = ws.update(cx, |w, cx| {
            w.begin_call(owner);
            let r = w.target_review(cx);
            w.end_call();
            r
        });
        Ok(review.map(|r| (r.read(cx).key.clone(), r.read(cx).label.clone())))
    })
    .and_then(Result::ok)
    .flatten()
}

/// The stored id of a comparison, registered if new. Its last use is now.
fn comparison_id(store: &Store, key: &ComparisonKey, label: &str) -> Result<String, String> {
    store.comparison(key, label).map(|c| c.id).map_err(|e| e.to_string())
}

/// The id of a comparison an agent only looks at: read, and registered only if new, so a look
/// doesn't count as a use.
pub(crate) fn known_comparison_id(store: &Store, key: &ComparisonKey, label: &str) -> Option<String> {
    match store.find_comparison(key) {
        Ok(Some(c)) => Some(c.id),
        _ => store.comparison(key, label).ok().map(|c| c.id),
    }
}

/// The comparison an annotation tool works on: `comparison` (an id; `"all"` with `all`: every
/// comparison, None), else the one `paths`, `cached` or `repo` name, else that of the caller's
/// tab in front, else the uncommitted changes at `cwd`.
fn note_comparison(args: &Value, caller: &Caller, cwd: &Path, all: bool, cx: &mut App) -> Result<Option<String>, String> {
    let store = annotations::store(cx).ok_or("the annotation database is not available")?;
    if let Some(id) = s(args, "comparison") {
        if all && id == "all" {
            return Ok(None);
        }
        let c = store.comparison_by_id(&id).map_err(|e| e.to_string())?;
        return c.map(|c| Some(c.id)).ok_or_else(|| format!("no comparison {id}"));
    }
    let (key, label) = if names_comparison(args) {
        crate::ui::review::comparison_key(Some(&cli::origin_in(&comparison_args(args), cwd)), "")
    } else {
        let project = caller.project(args, cx);
        match tab_comparison(caller, project.as_deref(), cx) {
            Some(k) => k,
            None => crate::ui::review::comparison_key(Some(&cli::origin_in(&Args::default(), cwd)), ""),
        }
    };
    comparison_id(&store, &key, &label).map(Some)
}

/// What a review tool (or `diff`) compares: the command line arguments and the folder they are
/// taken from. `comparison` (an id) first, else `paths`, `cached` or `repo`, else (with
/// `tab`) the comparison of the caller's tab in front, else the uncommitted changes at `cwd`.
fn review_target(args: &Value, caller: &Caller, tab: bool, cx: &mut App) -> Result<(Args, PathBuf), String> {
    let cwd = cwd(args, caller.default_cwd().as_deref());
    if let Some(id) = s(args, "comparison") {
        let store = annotations::store(cx).ok_or("the annotation database is not available")?;
        let c = store.comparison_by_id(&id).map_err(|e| e.to_string())?.ok_or_else(|| format!("no comparison {id}"))?;
        return parse_key(&c.key)
            .as_ref()
            .and_then(args_of_key)
            .ok_or_else(|| format!("comparison {id} ({}) is not of folders, files or git revisions: pass `paths`", c.label));
    }
    if !names_comparison(args) && tab {
        let project = caller.project(args, cx);
        if let Some(target) = tab_comparison(caller, project.as_deref(), cx).and_then(|(key, _)| args_of_key(&key)) {
            return Ok(target);
        }
    }
    Ok((comparison_args(args), cwd))
}

/// A comparison key back from its stored form (see `ComparisonKey`'s `Display`).
fn parse_key(stored: &str) -> Option<ComparisonKey> {
    if let Some(rest) = stored.strip_prefix("git:") {
        let mut parts = rest.split('|');
        let common = PathBuf::from(parts.next()?);
        let revs = parts.next()?.to_string();
        let worktree = match parts.next() {
            Some(wt) => {
                let (path, head) = split_worktree(wt.strip_prefix("wt:")?)?;
                Some(Worktree { path: PathBuf::from(path), head: head.to_string() })
            }
            None => None,
        };
        return Some(ComparisonKey::Git { common, revs, worktree });
    }
    if let Some(rest) = stored.strip_prefix("paths:") {
        return Some(ComparisonKey::Paths(rest.split('|').map(PathBuf::from).collect()));
    }
    stored.strip_prefix("view:").map(|v| ComparisonKey::View(v.to_string()))
}

/// `<path>@<branch>` of a worktree, where both may hold an `@`: at the last `@` before which
/// is a folder (the worktree), else at the first one (branch names have an `@` more often than
/// folders).
fn split_worktree(wt: &str) -> Option<(&str, &str)> {
    let at: Vec<usize> = wt.match_indices('@').map(|(i, _)| i).collect();
    let i = at.iter().rev().find(|&&i| Path::new(&wt[..i]).is_dir()).or(at.first()).copied()?;
    Some((&wt[..i], &wt[i + 1..]))
}

/// The command line that compares `key` again, with the folder it is taken from. None for a
/// view without one (a compare with the clipboard).
fn args_of_key(key: &ComparisonKey) -> Option<(Args, PathBuf)> {
    match key {
        ComparisonKey::Git { common, revs, worktree } => {
            let repo = match worktree {
                Some(w) => w.path.clone(),
                None if common.file_name().is_some_and(|n| n == ".git") => common.parent()?.to_path_buf(),
                None => common.clone(),
            };
            let (paths, cached) = match revs.as_str() {
                "uncommitted" => (Vec::new(), false),
                "staged" => (Vec::new(), true),
                r => (r.split(' ').map(str::to_string).collect(), false),
            };
            Some((Args { paths, cached, repo: Some(repo.clone()), ..Default::default() }, repo))
        }
        ComparisonKey::Paths(paths) => {
            let cwd = paths.first()?.parent()?.to_path_buf();
            Some((Args { paths: paths.iter().map(|p| p.display().to_string()).collect(), ..Default::default() }, cwd))
        }
        ComparisonKey::View(_) => None,
    }
}

/// The text of the lines notes are put on: from the sides of a git comparison (a revision's
/// blob, the index or the working tree), else from the file on disk. A note's anchor is that
/// text, by which it finds its line again after edits.
enum Anchors {
    /// A git comparison: the old and new side, and the folders of the repository the notes'
    /// paths are in.
    Git([fastdiff_tree::SharedSource; 2], Vec<PathBuf>),
    /// A git comparison that can't be resolved now (a branch deleted since, a git error): no
    /// anchors, since the file on disk is neither side.
    Unknown,
    /// Folders or files: a note is on the file itself.
    Disk,
}

impl Anchors {
    fn of(store: &Store, comparison: &str) -> Anchors {
        let Some(key) = store.comparison_by_id(comparison).ok().flatten().and_then(|c| parse_key(&c.key)) else { return Anchors::Unknown };
        if !matches!(key, ComparisonKey::Git { .. }) {
            return Anchors::Disk;
        }
        let git = (|| {
            let (args, cwd) = args_of_key(&key)?;
            let Request::Trees(spec) = cli::resolve_in(&args, &cwd).ok()? else { return None };
            let workdir = spec.repo.as_ref()?.workdir()?;
            let sources: [fastdiff_tree::SharedSource; 2] = [spec.sources.first()?.clone(), spec.sources.get(1)?.clone()];
            let dirs = [Some(workdir.clone()), workdir.canonicalize().ok()].into_iter().flatten().collect();
            Some(Anchors::Git(sources, dirs))
        })();
        git.unwrap_or(Anchors::Unknown)
    }

    /// The text of 1-based `line` of `path` on `side` (None: the new side); empty if unknown.
    fn line(&self, path: &Path, side: Option<Side>, line: u32) -> String {
        let old = side == Some(Side::Old);
        let text = match self {
            Anchors::Git(sources, dirs) => {
                let paths = [Some(path.to_path_buf()), path.canonicalize().ok()];
                let rel = paths.iter().flatten().find_map(|p| dirs.iter().find_map(|d| p.strip_prefix(d).ok().map(Path::to_path_buf)));
                rel.and_then(|r| sources[usize::from(!old)].read(&r.to_string_lossy().replace('\\', "/")).ok()).map(|b| String::from_utf8_lossy(&b).into_owned())
            }
            // The old side's text of folders or files isn't known.
            Anchors::Unknown => None,
            Anchors::Disk if old => None,
            Anchors::Disk => std::fs::read_to_string(path).ok(),
        };
        text.and_then(|t| t.lines().nth(line.saturating_sub(1) as usize).map(str::to_string)).unwrap_or_default()
    }
}

/// Whether note `a` is the caller's own. `mine`: the caller's names ([`Caller::own_names`]),
/// its current one first. The names of earlier versions count only in comparison `here` (the
/// one the call works on), so an old, shared name like the client's alone doesn't reach other
/// projects' notes.
fn is_own(a: &Annotation, mine: &[String], here: Option<&str>) -> bool {
    a.author == mine[0] || (here == Some(a.comparison.as_str()) && mine[1..].contains(&a.author))
}

/// Whether the caller may change or delete note `a`: never one by the user, one by another
/// agent only with `force`. `mine` and `here` as for [`is_own`].
fn may_change(a: &Annotation, mine: &[String], here: Option<&str>, force: bool) -> Result<(), String> {
    if a.author.trim().eq_ignore_ascii_case(YOU) {
        Err(format!("annotation {} is by the user; agents don't change or delete the user's notes", a.id))
    } else if !is_own(a, mine, here) && !force {
        Err(format!("annotation {} is by {}, not by you ({}); pass force: true to change another agent's note", a.id, a.author, mine[0]))
    } else {
        Ok(())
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
            let who = Who::of(&args, &caller, cx);
            let store = annotations::store(cx);
            let target = review_target(&args, &caller, name != "diff", cx);
            let session = changes(&name).then(|| caller.short_session()).flatten();
            flush_reviews(cx);
            // Off the UI thread: a large comparison takes a while.
            let task = cx.background_executor().spawn({
                let name = name.clone();
                async move { review_tool(&name, &args, &target?, store.as_deref(), &who) }
            });
            cx.spawn(async move |cx| {
                let result = task.await.map(|(r, comparison)| with_ids(r, comparison.as_deref(), session.as_deref()));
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
    let session = changes(name).then(|| caller.short_session()).flatten();
    if name == "set_status" {
        return Ok(with_ids(set_status(args, caller, cx), None, session.as_deref()));
    }
    let result = call_tool_inner(name, args, caller, cx).map(|(r, comparison)| with_ids(r, comparison.as_deref(), session.as_deref()));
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
    let client = caller.client.as_deref().map(str::trim).filter(|c| !c.is_empty() && !c.eq_ignore_ascii_case(YOU));
    let agent = s(args, "author").filter(|a| !a.trim().eq_ignore_ascii_case(YOU)).or(client.map(str::to_string)).unwrap_or_else(|| "agent".into());
    let project = caller.project(args, cx);
    let label = in_window(cx, project.as_deref(), |ws, _, cx| Ok(ws.read(cx).client_label(&key))).and_then(Result::ok).flatten();
    agent_status::set(&key, &agent, label.as_deref(), &message, cx);
    ToolResult::Ok(format!(
        "fastdiff shows \"{agent} is working: {message}\". It goes away when you show your result \
         (show_diff, show_file, goto, show_tour, set_review_guide) or call set_status with done: true."
    ))
}

/// A tool's result and the id of the comparison it worked on.
type Answer = Result<(ToolResult, Option<String>), String>;

fn call_tool_inner(name: &str, args: &Value, caller: &Caller, cx: &mut App) -> Answer {
    let args = args.clone();
    let client_cwd = caller.default_cwd();
    if matches!(name, "diff" | "get_review" | "get_review_report" | "set_review_guide") {
        flush_reviews(cx);
        let target = review_target(&args, caller, name != "diff", cx)?;
        let who = Who::of(&args, caller, cx);
        return review_tool(name, &args, &target, annotations::store(cx).as_deref(), &who);
    }
    if matches!(name, "add_annotations" | "list_annotations" | "update_annotation" | "delete_annotations" | "clear_annotations") {
        return annotation_call(name, &args, caller, cx);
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
            (Some(Ok(())), Some(_)) => Ok((ToolResult::Ok(format!("Opened a fastdiff window{what}.")), None)),
            (Some(Ok(())), None) => Ok((ToolResult::Ok(format!("The fastdiff window{what} is open; it is in front now.")), None)),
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
        // What it shows now: the comparison of the caller's tab in front.
        Some(Ok(r)) => {
            let comparison = match name {
                "get_view" => None,
                _ => tab_comparison(caller, project.as_deref(), cx).and_then(|(key, label)| annotations::store(cx).and_then(|st| known_comparison_id(&st, &key, &label))),
            };
            Ok((r, comparison))
        }
        Some(Err(e)) if e.is_empty() => Err(format!("unknown tool {name}")),
        Some(Err(e)) => Err(e),
        None if name == "get_view" => Ok((
            ToolResult::Json(json!({
                "window": false,
                "tabs": [],
                "message": "No fastdiff window is open for this project. show_diff, show_file, goto, show_tour and open_window open one.",
            })),
            None,
        )),
        None if matches!(name, "show_diff" | "show_file" | "show_tour" | "goto") => Err("No fastdiff window is open.".into()),
        None => Err(format!("unknown tool {name}")),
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
    /// From the `reader` / `author` argument, else the caller's identity (its client's name and
    /// session label), the same in every session of that agent.
    fn of(args: &Value, caller: &Caller, cx: &App) -> Who {
        let reader = s(args, "reader").filter(|r| !r.trim().eq_ignore_ascii_case(YOU)).unwrap_or_else(|| caller.identity(cx));
        Who { reader, author: caller.author(args, cx) }
    }
}

/// `diff` and the review tools, on the comparison `target` (see [`review_target`]): no window
/// needed. Returns the comparison's id with the result, when the database is there.
fn review_tool(name: &str, args: &Value, target: &(Args, PathBuf), store: Option<&Store>, who: &Who) -> Answer {
    let err = |e: anyhow::Error| format!("{e:#}");
    let (cargs, cwd) = (&target.0, target.1.clone());
    if name == "diff" {
        let q = DiffQuery {
            paths: cargs.paths.clone(),
            cwd: cwd.clone(),
            cached: cargs.cached,
            repo: cargs.repo.clone(),
            files: strings(args, "files"),
            context: u(args, "context").unwrap_or(3),
            stat_only: b(args, "stat"),
            ignore_whitespace: b(args, "ignore_whitespace"),
            max_bytes: u(args, "max_bytes").map_or(200_000, |v| v as usize),
        };
        let (text, read) = textdiff::diff_read(&q).map_err(err)?;
        // What the agent was given counts as read by it, in the comparison's review.
        let (key, label) = crate::ui::review::comparison_key(Some(&cli::origin_in(&q.args(), &cwd)), "");
        if let Some(store) = store.filter(|_| !read.is_empty())
            && let Err(e) = headless_review::credit_reader(store, &key, &label, &read, &q.options(), &who.reader)
        {
            log::warn!("review coverage for {}: {e:#}", who.reader);
        }
        // The id in a line before the patch, which `git apply` skips; none after it.
        let text = match store.and_then(|store| comparison_id(store, &key, &label).ok()) {
            Some(id) => format!("(comparison {id})\n{text}"),
            None => text,
        };
        return Ok((ToolResult::Ok(text), None));
    }
    let cmp = Comparison::resolve(cargs, &cwd, Default::default()).map_err(err)?;
    let id = store.and_then(|store| comparison_id(store, &cmp.key, &cmp.label).ok());
    let a = cmp.analyze();
    let result = match name {
        "get_review" => ToolResult::Json(headless_review::review_json(&cmp, &a, store)),
        "get_review_report" => {
            let options = fastdiff_review::report::Options {
                excerpts: b(args, "excerpts"),
                agent_notes: args.get("agent_notes").and_then(Value::as_bool).unwrap_or(true),
                open_only: b(args, "open_only"),
            };
            ToolResult::Ok(headless_review::report_markdown(&cmp, &a, store, options))
        }
        "set_review_guide" => {
            let store = store.ok_or("the annotation database is not available")?;
            let guide = guide_arg(args, &cmp, &cwd)?;
            headless_review::set_guide(store, &cmp, &a, &who.author, &guide).map(ToolResult::Json).map_err(err)?
        }
        _ => return Err(format!("unknown tool {name}")),
    };
    // The report goes into pull requests as it is: no id line in it (`get_review` has the id).
    Ok((result, id.filter(|_| name != "get_review_report")))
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

/// The annotation tools, on the comparison [`note_comparison`] finds. Agents change and delete
/// only their own notes (by the author they act as), another agent's with `force`, the user's
/// never.
fn annotation_call(name: &str, args: &Value, caller: &Caller, cx: &mut App) -> Answer {
    let store = annotations::store(cx).ok_or("the annotation database is not available")?;
    let cwd = cwd(args, caller.default_cwd().as_deref());
    let err = |e: fastdiff_annotations::Error| e.to_string();
    let force = b(args, "force");
    let me = caller.author(args, cx);
    let mine = caller.own_names(args, cx);
    let result = match name {
        "add_annotations" => {
            let notes = args.get("notes").and_then(Value::as_array).ok_or("notes is required")?;
            let author = me.clone();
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
            let comparison = note_comparison(args, caller, &cwd, false, cx)?.ok_or("no comparison")?;
            let anchors = Anchors::of(&store, &comparison);
            let mut ids = Vec::new();
            for n in notes {
                let file = s(n, "file").ok_or("every note needs a file")?;
                let path = abs(&file, &cwd);
                let line = u(n, "line").ok_or("every note needs a line")?;
                let side = s(n, "side").map(|v| v.parse::<Side>().map_err(|e| e.to_string())).transpose()?;
                // The line's text on its side, so the note finds its line after edits.
                let anchor = anchors.line(&path, side, line);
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
            (ToolResult::Json(json!({ "ids": ids, "author": author })), Some(comparison))
        }
        "list_annotations" => {
            let comparison = note_comparison(args, caller, &cwd, true, cx)?;
            let filter = Filter {
                comparison: comparison.clone(),
                path: s(args, "file").map(|f| abs(&f, &cwd)),
                under: topic_scope(args, &cwd),
                topic: s(args, "topic"),
                author: s(args, "author"),
                include_resolved: b(args, "include_resolved"),
                ..Default::default()
            };
            return Ok((ToolResult::Json(json!({ "annotations": store.list(&filter).map_err(err)? })), comparison));
        }
        "update_annotation" => {
            let id = args.get("id").and_then(Value::as_i64).ok_or("id is required")?;
            let note = store.get(id).map_err(err)?.ok_or_else(|| format!("no annotation {id}"))?;
            // The comparison matters only for a note under one of the caller's earlier names.
            let here = if note.author == mine[0] { None } else { note_comparison(args, caller, &cwd, false, cx).ok().flatten() };
            may_change(&note, &mine, here.as_deref(), force)?;
            let change = Change {
                body: s(args, "body"),
                kind: kind(args)?,
                line: u(args, "line"),
                end_line: u(args, "end_line"),
                resolved: args.get("resolved").and_then(Value::as_bool),
                step: u(args, "step"),
                ..Default::default()
            };
            let updated = store.update(id, change).map_err(err)?;
            let comparison = updated.comparison.clone();
            (ToolResult::Json(json!(updated)), Some(comparison))
        }
        "delete_annotations" => {
            let (notes, comparison) = match args.get("ids").and_then(Value::as_array) {
                Some(ids) => {
                    let mut notes = Vec::new();
                    for id in ids.iter().filter_map(Value::as_i64) {
                        notes.extend(store.get(id).map_err(err)?);
                    }
                    (notes, note_comparison(args, caller, &cwd, false, cx).ok().flatten())
                }
                None => {
                    let comparison = note_comparison(args, caller, &cwd, true, cx)?;
                    let filter = Filter {
                        comparison: comparison.clone(),
                        path: s(args, "file").map(|f| abs(&f, &cwd)),
                        under: topic_scope(args, &cwd),
                        topic: s(args, "topic"),
                        author: s(args, "author"),
                        include_resolved: true,
                        ..Default::default()
                    };
                    if filter.path.is_none() && filter.under.is_none() && filter.topic.is_none() && filter.author.is_none() {
                        return Err("give ids, or at least one of topic, file, under, author (clear_annotations deletes all your notes of a comparison)".into());
                    }
                    (store.list(&filter).map_err(err)?, comparison)
                }
            };
            let (mut deleted, mut users, mut others) = (0, 0, 0);
            for note in &notes {
                match may_change(note, &mine, comparison.as_deref(), force) {
                    Ok(()) => deleted += usize::from(store.delete(note.id).map_err(err)?),
                    Err(_) if note.author.trim().eq_ignore_ascii_case(YOU) => users += 1,
                    Err(_) => others += 1,
                }
            }
            let mut text = format!("Deleted {deleted} annotation{}.", if deleted == 1 { "" } else { "s" });
            if users > 0 {
                text.push_str(&format!(" Left {users} by the user: agents don't delete the user's notes."));
            }
            if others > 0 {
                text.push_str(&format!(" Left {others} by other agents (you are {me}); force: true deletes those."));
            }
            (ToolResult::Ok(text), comparison)
        }
        "clear_annotations" => {
            let comparison = note_comparison(args, caller, &cwd, false, cx)?.ok_or("no comparison")?;
            let mut n = 0;
            for author in &mine {
                let filter = Filter {
                    comparison: Some(comparison.clone()),
                    author: Some(author.clone()),
                    topic: s(args, "topic"),
                    include_resolved: true,
                    ..Default::default()
                };
                n += store.delete_where(&filter).map_err(err)?;
            }
            let topic = s(args, "topic").map(|t| format!(" of topic {t}")).unwrap_or_default();
            (ToolResult::Ok(format!("Deleted {n} of your annotations{topic} (author {me}).")), Some(comparison))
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
                "clear_annotations",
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

    /// Agents read and write under their client's name and project, never as the user. A
    /// label is for display: it changes neither, and neither does a new connection.
    #[gpui::test]
    fn who_reads(cx: &mut gpui::TestAppContext) {
        crate::ui::test_app(cx, |_| {});
        let dir = TestDir::new("fastdiff-mcp-who-");
        let [repo, worktree, _, folder] = projects(&dir);
        std::fs::create_dir_all(repo.join("sub")).unwrap();
        let at = |cwd: &Path, session: &str| Caller { client: Some("claude-code".into()), session: Some(session.into()), cwd: Some(cwd.to_path_buf()) };
        let caller = at(&repo.join("sub"), "3f2a9c1b77aa");
        cx.update(|cx| {
            let w = Who::of(&json!({}), &caller, cx);
            assert_eq!((w.reader.as_str(), w.author.as_str()), ("claude-code (repo)", "claude-code (repo)"), "the repository, not the folder");
            let w = Who::of(&json!({ "reader": "You", "author": "you" }), &caller, cx);
            assert_eq!((w.reader.as_str(), w.author.as_str()), ("claude-code (repo)", "claude-code (repo)"), "agents can't act as the user");
            let w = Who::of(&json!({ "reader": "rev-bot" }), &Caller::default(), cx);
            assert_eq!((w.reader.as_str(), w.author.as_str()), ("rev-bot", "agent"));
            assert_eq!(at(&worktree, "77aa").identity(cx), "claude-code (repo)", "a worktree is the same project");
            assert_eq!(at(&folder, "77aa").identity(cx), "claude-code (folder)");
            // A label doesn't change who the agent is; notes under the label it had count as its own.
            caller.register(&json!({ "label": "  docs " }), "set_status", cx);
            assert_eq!(caller.identity(cx), "claude-code (repo)");
            assert_eq!(caller.own_names(&json!({}), cx), ["claude-code (repo)", "claude-code", "claude-code (docs)", "claude-code (sub)"]);
            assert_eq!(caller.own_names(&json!({ "author": "rev-bot" }), cx), ["rev-bot"]);
            assert_eq!(caller.short_session().as_deref(), Some("s-3f2a9c"));
            connection_ended("3f2a9c1b77aa", cx);
            assert_eq!(caller.identity(cx), "claude-code (repo)");
        });
    }

    #[test]
    fn comparison_keys_give_their_command_line_back() {
        let git = ComparisonKey::Git {
            common: "/r/.git".into(),
            revs: "main..side".into(),
            worktree: None,
        };
        let wt = ComparisonKey::Git {
            common: "/r/.git".into(),
            revs: "uncommitted".into(),
            worktree: Some(Worktree { path: "/r-wt".into(), head: "side".into() }),
        };
        let paths = ComparisonKey::Paths(vec!["/x/a".into(), "/x/b".into()]);
        // An `@` in a branch name, and in the worktree's folder (found on disk).
        let tmp = TestDir::new("fastdiff-mcp-at-");
        std::fs::create_dir_all(tmp.join("wt@2")).unwrap();
        let at_branch = ComparisonKey::Git { common: "/r/.git".into(), revs: "uncommitted".into(), worktree: Some(Worktree { path: "/r-wt".into(), head: "me@fix".into() }) };
        let at_both = ComparisonKey::Git { common: "/r/.git".into(), revs: "main".into(), worktree: Some(Worktree { path: tmp.join("wt@2"), head: "me@fix".into() }) };
        for key in [&git, &wt, &paths, &ComparisonKey::View("clip".into()), &at_branch, &at_both] {
            assert_eq!(parse_key(&key.to_string()).as_ref(), Some(key));
        }
        let (args, cwd) = args_of_key(&git).unwrap();
        assert_eq!((args.paths, args.repo, cwd), (vec!["main..side".to_string()], Some(PathBuf::from("/r")), PathBuf::from("/r")));
        let (args, _) = args_of_key(&wt).unwrap();
        assert_eq!((args.paths.len(), args.cached, args.repo), (0, false, Some(PathBuf::from("/r-wt"))));
        let staged = ComparisonKey::Git { common: "/r/.git".into(), revs: "staged".into(), worktree: Some(Worktree { path: "/r".into(), head: "main".into() }) };
        assert!(args_of_key(&staged).unwrap().0.cached);
        let (args, cwd) = args_of_key(&paths).unwrap();
        assert_eq!((args.paths, cwd), (vec!["/x/a".to_string(), "/x/b".to_string()], PathBuf::from("/x")));
        assert!(args_of_key(&ComparisonKey::View("clip".into())).is_none());
    }

    /// Notes belong to a comparison: the one of the agent's tab by default, or the one it
    /// names. Agents change only their own notes, other agents' with force, the user's never.
    #[gpui::test]
    fn notes_by_comparison_and_owner(cx: &mut gpui::TestAppContext) {
        let (_ws, cx) = workspace(cx);
        let tmp = TestDir::new("fastdiff-mcp-scoped-");
        let dir = tmp.join("proj");
        for side in ["a", "b", "c"] {
            std::fs::create_dir_all(dir.join(side)).unwrap();
            std::fs::write(dir.join(side).join("x.rs"), format!("{side}\n")).unwrap();
        }
        let agent = |session: &str, client: &str| Caller { client: Some(client.into()), session: Some(session.into()), cwd: Some(dir.clone()) };
        let (alpha, beta) = (agent("aaaaaaaa", "alpha"), agent("bbbbbbbb", "beta"));
        let call = |cx: &mut gpui::VisualTestContext, caller: &Caller, name: &str, args: Value| {
            let r = std::ops::DerefMut::deref_mut(cx).update(|cx| call_tool_as(name, &args, caller, cx));
            cx.run_until_parked();
            r.map(|r| match r {
                ToolResult::Ok(t) => Value::String(t),
                ToolResult::Json(v) => v,
                ToolResult::Err(e) => panic!("{name}: {e}"),
            })
        };
        let ok = |cx: &mut gpui::VisualTestContext, caller: &Caller, name: &str, args: Value| call(cx, caller, name, args).unwrap_or_else(|e| panic!("{name}: {e}"));
        let ids = |v: &Value| v["annotations"].as_array().unwrap().iter().map(|a| a["id"].as_i64().unwrap()).collect::<Vec<_>>();

        // alpha shows a/b: its notes go to that comparison, the one get_view names.
        let shown = ok(cx, &alpha, "show_diff", json!({ "paths": ["a", "b"] }));
        let view = ok(cx, &alpha, "get_view", json!({}));
        let ab = view["tabs"][0]["comparison"].as_str().unwrap().to_string();
        assert!(ab.starts_with("c-"), "{view}");
        assert_eq!(view["session"], "s-aaaaaa");
        assert!(shown.as_str().unwrap().ends_with(&format!("(comparison {ab}, session s-aaaaaa)")), "{shown}");
        let added = ok(cx, &alpha, "add_annotations", json!({ "topic": "t", "notes": [{ "file": "b/x.rs", "line": 1, "body": "one" }] }));
        assert_eq!(added["comparison"], ab.as_str(), "{added}");
        assert_eq!((added["author"].as_str(), added["session"].as_str()), (Some("alpha (proj)"), Some("s-aaaaaa")));
        let mine = added["ids"][0].as_i64().unwrap();
        // beta names another comparison by its paths; the user has a note in a/b too.
        let other = ok(cx, &beta, "add_annotations", json!({ "paths": ["a", "c"], "topic": "t", "notes": [{ "file": "c/x.rs", "line": 1, "body": "two" }] }));
        let ac = other["comparison"].as_str().unwrap().to_string();
        assert_ne!(ac, ab);
        let theirs = ok(cx, &beta, "add_annotations", json!({ "comparison": ab, "notes": [{ "file": "b/x.rs", "line": 1, "body": "three" }] }))["ids"][0].as_i64().unwrap();
        let store = cx.update(|_, cx| annotations::store(cx).unwrap());
        let users = store
            .add(NewAnnotation { comparison: ab.clone(), path: dir.join("b/x.rs"), line: 1, body: "mine".into(), author: YOU.into(), ..Default::default() })
            .unwrap()
            .id;

        // list: the tab's comparison by default, another by id, or all.
        assert_eq!(ids(&ok(cx, &alpha, "list_annotations", json!({}))), [mine, theirs, users]);
        assert_eq!(ids(&ok(cx, &alpha, "list_annotations", json!({ "comparison": ac }))).len(), 1);
        // (The tests of a process share one database: only the notes of this test's folder.)
        assert_eq!(ids(&ok(cx, &alpha, "list_annotations", json!({ "comparison": "all", "under": dir }))).len(), 4);
        assert!(call(cx, &alpha, "list_annotations", json!({ "comparison": "c-000000" })).is_err());

        // Changing: own notes only, others' with force, the user's never.
        assert!(ok(cx, &alpha, "update_annotation", json!({ "id": mine, "body": "one!" }))["body"] == "one!");
        let e = call(cx, &alpha, "update_annotation", json!({ "id": theirs, "body": "x" })).unwrap_err();
        assert!(e.contains("by beta (proj)") && e.contains("force"), "{e}");
        ok(cx, &alpha, "update_annotation", json!({ "id": theirs, "resolved": true, "force": true }));
        let e = call(cx, &alpha, "update_annotation", json!({ "id": users, "resolved": true, "force": true })).unwrap_err();
        assert!(e.contains("by the user"), "{e}");
        let r = ok(cx, &alpha, "delete_annotations", json!({ "ids": [mine, theirs, users] }));
        assert!(r.as_str().unwrap().starts_with("Deleted 1 annotation. Left 1 by the user"), "{r}");
        assert!(r.as_str().unwrap().contains("Left 1 by other agents (you are alpha (proj))"), "{r}");
        assert!(store.get(theirs).unwrap().is_some() && store.get(users).unwrap().is_some());

        // A note under an old name (the client's alone) is alpha's own in the comparison it
        // works on, not elsewhere, also by id.
        let old = |comparison: &str| store.add(NewAnnotation { comparison: comparison.into(), path: dir.join("b/x.rs"), line: 1, body: "old".into(), author: "alpha".into(), ..Default::default() }).unwrap().id;
        let (old_here, old_there) = (old(&ab), old(&ac));
        ok(cx, &alpha, "update_annotation", json!({ "id": old_here, "body": "old, still mine" }));
        let e = call(cx, &alpha, "update_annotation", json!({ "id": old_there, "body": "x" })).unwrap_err();
        assert!(e.contains("not by you (alpha (proj))"), "{e}");
        ok(cx, &alpha, "update_annotation", json!({ "id": old_there, "comparison": ac, "body": "named, so mine" }));
        let r = ok(cx, &alpha, "delete_annotations", json!({ "ids": [old_here, old_there] }));
        assert!(r.as_str().unwrap().starts_with("Deleted 1 annotation. Left 1 by other agents"), "{r}");
        store.delete(old_there).unwrap();

        // clear: the caller's own notes of one comparison.
        ok(cx, &alpha, "add_annotations", json!({ "topic": "u", "notes": [{ "file": "b/x.rs", "line": 1, "body": "four" }] }));
        ok(cx, &alpha, "add_annotations", json!({ "paths": ["a", "c"], "notes": [{ "file": "c/x.rs", "line": 1, "body": "five" }] }));
        let r = ok(cx, &alpha, "clear_annotations", json!({}));
        assert!(r.as_str().unwrap().starts_with("Deleted 1 of your annotations (author alpha (proj))"), "{r}");
        assert_eq!(ids(&ok(cx, &alpha, "list_annotations", json!({ "comparison": "all", "under": dir, "author": "alpha (proj)" }))).len(), 1, "the note in a/c stays");
        assert_eq!(ids(&ok(cx, &alpha, "list_annotations", json!({}))), [users], "beta's resolved note is hidden, the user's stays");

        // The review tools take the id and name the comparison back.
        let r = ok(cx, &alpha, "get_review", json!({ "comparison": ab }));
        assert_eq!((r["comparison"].as_str(), r["label"].is_string()), (Some(ab.as_str()), true), "{r}");
        let r = ok(cx, &alpha, "get_review", json!({}));
        assert_eq!(r["comparison"], ab.as_str(), "the tab in front by default");
        let d = ok(cx, &beta, "diff", json!({ "comparison": ac }));
        assert!(d.as_str().unwrap().starts_with(&format!("(comparison {ac})\n")) && d.as_str().unwrap().ends_with("+c\n"), "the id before the patch: {d}");

        // Looking writes nothing: a use would set the label (and the last use) again.
        let key = parse_key(&store.comparison_by_id(&ab).unwrap().unwrap().key).unwrap();
        store.comparison(&key, "renamed").unwrap();
        assert_eq!(ok(cx, &alpha, "get_view", json!({}))["tabs"][0]["comparison"], ab.as_str());
        assert_eq!(store.comparison_by_id(&ab).unwrap().unwrap().label, "renamed");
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

    /// A note on a revision comparison is anchored in that revision's text, not in the file on
    /// disk: on the new side by default, on the old one with `side: "old"`.
    #[gpui::test]
    fn notes_are_anchored_in_their_side(cx: &mut gpui::TestAppContext) {
        let (_ws, cx) = workspace(cx);
        let dir = TestDir::new("fastdiff-mcp-anchor-");
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .env("GIT_AUTHOR_NAME", "T")
                .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
                .env("GIT_COMMITTER_NAME", "T")
                .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        let write = |x: &str| std::fs::write(repo.join("x.rs"), format!("fn f() {{\n    let x = {x};\n}}\n")).unwrap();
        write("1");
        git(&["init", "-q", "-b", "main"]);
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "one"]);
        git(&["checkout", "-q", "-b", "a"]);
        write("10");
        git(&["commit", "-q", "-am", "ten"]);
        git(&["checkout", "-q", "main"]);
        // Neither side is what is on disk now.
        write("5");
        let caller = Caller { client: Some("t".into()), session: Some("anchor0000".into()), cwd: Some(repo.clone()) };
        let added = std::ops::DerefMut::deref_mut(cx).update(|cx| {
            call_tool_as("add_annotations", &json!({ "paths": ["main..a"], "notes": [
                { "file": "x.rs", "line": 2, "body": "new" }, { "file": "x.rs", "line": 2, "side": "old", "body": "old" }] }), &caller, cx)
        });
        let Ok(ToolResult::Json(added)) = added else { panic!("{added:?}") };
        let store = cx.update(|_, cx| annotations::store(cx).unwrap());
        let anchor = |i: usize| store.get(added["ids"][i].as_i64().unwrap()).unwrap().unwrap().anchor;
        assert_eq!((anchor(0).as_str(), anchor(1).as_str()), ("    let x = 10;", "    let x = 1;"));
        // A branch gone: no anchor, not the disk's text.
        git(&["branch", "-q", "-D", "a"]);
        let again = std::ops::DerefMut::deref_mut(cx).update(|cx| {
            call_tool_as("add_annotations", &json!({ "comparison": added["comparison"], "notes": [{ "file": "x.rs", "line": 2, "body": "gone" }] }), &caller, cx)
        });
        let Ok(ToolResult::Json(again)) = again else { panic!("{again:?}") };
        assert_eq!(store.get(again["ids"][0].as_i64().unwrap()).unwrap().unwrap().anchor, "");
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
        // A label given before the window exists names the session's tab once it opens.
        call(cx, "s4", &folder, "set_status", json!({ "message": "Looking", "label": "review" })).unwrap();
        call(cx, "s4", &folder, "show_diff", json!({ "paths": ["f.txt", "f.txt"] })).unwrap();
        assert_eq!(windows(cx), 3);
        let view = call(cx, "s4", &folder, "get_view", json!({})).unwrap();
        assert_eq!(view["tabs"][0]["label"], "review", "{view}");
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
        assert_eq!(call(cx, "set_status", json!({ "message": "  " }), &agent("c3")), "Status cleared.\n(session s-c3)");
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
        assert!(shown.as_str().unwrap().contains("in review mode\n(comparison c-"), "{shown}");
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
