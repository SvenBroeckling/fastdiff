//! GPUI front end.

mod actions;
pub mod agent_status;
pub mod annotations;
pub mod review;
pub mod buffer;
pub mod overview;
pub mod review_git;
pub mod review_ui;
mod gutter;
mod tour;
mod cards;
mod bookmarks;
mod colors;
mod command;
mod definitions;
mod file_view;
mod goto_file;
mod menu_bar;
mod menus;
mod palette;
mod search;
mod settings_dialog;
mod shortcuts;
mod start;
mod text_select;
pub mod state;
pub(crate) mod syntax;
mod tree_view;

use std::path::PathBuf;

use gpui::{
    AnyElement, App, AppContext as _, Context, DispatchPhase, Entity, Focusable,
    InteractiveElement as _, IntoElement, MouseButton, ParentElement as _, PathPromptOptions, Render,
    ScrollDelta, ScrollEvent, SharedString, StatefulInteractiveElement as _, Styled as _,
    Window, WindowBackgroundAppearance, WindowBounds, WindowOptions, canvas, div,
    prelude::FluentBuilder as _, px, size,
};
use gpui_component::{
    ActiveTheme as _, IconName, Root, Sizable as _, TitleBar, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    resizable::{h_resizable, resizable_panel},
    v_flex,
};

use crate::cli::{self, Args};
use crate::config::{self, Bookmark, Origin};
use crate::input::{FileSpec, Request};
use actions::*;
use file_view::FileDiffView;
use start::{StartEvent, StartView};
use tree_view::{TreeEvent, TreeView};

// Icons beyond gpui-kit's default set (the full Lucide catalog would add 7 MB).
gpui_kit_assets::icon_assets!(ExtraIcons, [BetweenHorizontalStart, Columns2, FoldVertical, Pilcrow, Rows2, Space, TextWrap, ListTree, List, Eye, EyeOff, ChevronsUpDown, ChevronsDownUp, Scale, RefreshCw, CaseSensitive, Search, MessageSquare, MessageSquareText, CircleQuestionMark, TriangleAlert, Lightbulb, Bookmark, Circle, CircleDot, CircleCheck, Flag, ArrowRightLeft, Copy, RadioTower, Pin, Columns3Cog]);

struct AppAssets;

impl gpui::AssetSource for AppAssets {
    fn load(&self, path: &str) -> gpui::Result<Option<std::borrow::Cow<'static, [u8]>>> {
        if let Ok(Some(bytes)) = ExtraIcons.load(path) {
            return Ok(Some(bytes));
        }
        gpui_kit_assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> gpui::Result<Vec<gpui::SharedString>> {
        let mut paths = gpui_kit_assets::Assets.list(path)?;
        paths.extend(ExtraIcons.list(path)?);
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}

/// The window for the comparison on the command line.
pub fn run(request: Request, origin: Option<Origin>, args: Args) {
    launch(Some((request, origin, args)));
}

/// `fastdiff --serve`: no window until an agent shows something or a comparison is handed over
/// from the command line.
pub fn serve() {
    launch(None);
}

fn launch(first: Option<(Request, Option<Origin>, Args)>) {
    let app = gpui_platform::application().with_assets(AppAssets);
    app.run(move |cx: &mut App| {
        gpui_component::init(cx);
        state::init(cx);
        actions::bind(cx);
        annotations::init(cx);
        review::init(cx);
        crate::mcp::init(cx);
        menus::install(cx);
        cx.on_action(|_: &Quit, cx| cx.quit());
        let serve = first.is_none();
        if serve {
            // gpui ends the app with its last window on Linux and Windows. `--serve` outlives its
            // windows while agents are connected, see `mcp::keep_alive`.
            cx.set_quit_mode(gpui::QuitMode::Explicit);
        }
        if serve && !crate::mcp::serves_local(cx) {
            // Another fastdiff has the endpoint, or the stdio setting is off.
            log::warn!("fastdiff --serve: {}", crate::mcp::status(cx));
            cx.quit();
            return;
        }
        if let Some((request, origin, args)) = first {
            let cwd = std::env::current_dir().ok();
            let project = cwd.map(|cwd| crate::mcp::project_key(&crate::mcp::project_dir(&args, &cwd)));
            match open_window(request, origin, args, cx) {
                Ok((handle, ws)) => crate::mcp::register_workspace(handle, ws.downgrade(), project, cx),
                Err(e) => {
                    eprintln!("fastdiff: cannot open window: {e:#}");
                    cx.quit();
                    return;
                }
            }
        }
        state::apply_appearance(cx);
        // A window from the command line ends with its last window; `--serve` when it has no
        // window and no agent any more, see `mcp::keep_alive`.
        cx.on_window_closed(move |cx, _| {
            if !serve && cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        crate::mcp::keep_alive(serve, cx);
        if !serve {
            cx.activate(true);
        }
    });
}

/// Open a window with a workspace for `request`.
pub(crate) fn open_window(request: Request, origin: Option<Origin>, args: Args, cx: &mut App) -> anyhow::Result<(gpui::AnyWindowHandle, Entity<Workspace>)> {
    let blur = state::settings(cx).blur;
    let bounds = WindowBounds::centered(None, size(px(1480.0), px(920.0)), cx);
    let options = WindowOptions {
        window_bounds: Some(bounds),
        window_background: if blur {
            WindowBackgroundAppearance::Blurred
        } else {
            WindowBackgroundAppearance::Opaque
        },
        app_id: Some("fastdiff".into()),
        ..TitleBar::window_options()
    };
    let slot = std::rc::Rc::new(std::cell::RefCell::new(None));
    let ws_slot = slot.clone();
    let window = cx.open_window(options, move |window, cx| {
        let ws = cx.new(|cx| Workspace::new(request, origin, args, window, cx));
        *ws_slot.borrow_mut() = Some(ws.clone());
        cx.new(|cx| Root::new(ws, window, cx))
    })?;
    let ws = slot.borrow_mut().take().ok_or_else(|| anyhow::anyhow!("the window has no workspace"))?;
    Ok((window.into(), ws))
}

enum TabView {
    Start(Entity<StartView>),
    File(Entity<FileDiffView>),
    Tree(Entity<TreeView>),
}

impl TabView {
    fn focus(&self, window: &mut Window, cx: &mut App) {
        match self {
            TabView::Start(v) => window.focus(&v.focus_handle(cx), cx),
            TabView::File(v) => window.focus(&v.focus_handle(cx), cx),
            TabView::Tree(v) => window.focus(&v.focus_handle(cx), cx),
        }
    }

    fn element(&self, cx: &App) -> AnyElement {
        match self {
            TabView::Start(v) => v.clone().into_any_element(),
            TabView::File(v) => v.clone().into_any_element(),
            // The comparison's own tab is its preview: the file selected in the navigator.
            TabView::Tree(v) => match (v.read(cx).overview(), v.read(cx).file_view()) {
                (Some(o), _) => o.clone().into_any_element(),
                (None, Some(f)) => f.clone().into_any_element(),
                (None, None) => div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(cx.theme().muted_foreground)
                    .child("Select a file to compare")
                    .into_any_element(),
            },
        }
    }
}

struct Tab {
    title: SharedString,
    view: TabView,
    origin: Option<Origin>,
    /// The folder or git comparison the tab belongs to: its navigator stays beside the tab.
    tree: Option<Entity<TreeView>>,
    /// The file a tab kept open from `tree` shows.
    path: Option<String>,
    /// Unique in the window, for finding a tab again after others came or went.
    id: u64,
    /// The MCP client (its connection key) that opened the tab; None: the user's own.
    owner: Option<String>,
    /// When its owner last used it (a tick of `Workspace::clock`).
    used: u64,
    /// The tour running in this tab; its card shows while the tab is active.
    tour: Option<tour::Tour>,
}

impl Tab {
    fn new(title: SharedString, view: TabView, origin: Option<Origin>, tree: Option<Entity<TreeView>>, path: Option<String>) -> Self {
        Tab { title, view, origin, tree, path, id: 0, owner: None, used: 0, tour: None }
    }
}

/// A tab being dragged to another place in the tab bar.
#[derive(Clone)]
struct DraggedTab {
    ix: usize,
    title: SharedString,
}

impl Render for DraggedTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .px_3()
            .py_1()
            .text_sm()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .bg(theme.tab_active)
            .text_color(theme.tab_active_foreground)
            .child(self.title.clone())
    }
}

/// An MCP client, as far as the window knows it.
#[derive(Default)]
struct Client {
    /// Its `clientInfo.name`.
    name: Option<String>,
    /// The working directory of its `fastdiff --mcp` bridge (checked: an existing folder).
    cwd: Option<PathBuf>,
    /// The label it gave itself (`label` of `show_diff` or `set_status`), cleaned.
    label: Option<String>,
    /// When the window first heard of it (a tick of `Workspace::clock`).
    since: u64,
    /// When its connection ended, if it did.
    ended_at: Option<u64>,
}

impl Client {
    /// Shown on its tabs: its own label, else its folder's name, else its name.
    fn label(&self) -> Option<String> {
        self.label
            .clone()
            .or_else(|| self.cwd.as_ref().and_then(|d| d.file_name()).and_then(|n| clean_label(&n.to_string_lossy())))
            .or_else(|| self.name.as_deref().and_then(clean_label))
    }
}

/// The longest label a tab shows, in characters.
const MAX_LABEL: usize = 32;

/// A label as shown: one line without control characters, trimmed, at most `MAX_LABEL`
/// characters. None if nothing is left.
fn clean_label(label: &str) -> Option<String> {
    let flat: String = label.split_whitespace().collect::<Vec<_>>().join(" ").chars().filter(|c| !c.is_control()).collect();
    let cut: String = flat.trim().chars().take(MAX_LABEL).collect();
    let cut = cut.trim_end();
    (!cut.is_empty()).then(|| cut.to_string())
}

/// Whether client `who` (None: the user, or a call without a client) may see and use `tab`:
/// its own tabs and the user's.
fn sees(who: Option<&str>, tab: &Tab) -> bool {
    match (who, tab.owner.as_deref()) {
        (Some(who), Some(owner)) => who == owner,
        _ => true,
    }
}

pub struct Workspace {
    tabs: Vec<Tab>,
    active: usize,
    args: Args,
    menu_bar: Entity<menu_bar::MenuBar>,
    /// The vim command line (`:`), while it is open.
    command_line: Option<Entity<InputState>>,
    /// Where the focus goes back to when the command line closes.
    command_return: Option<gpui::FocusHandle>,
    command_history: Vec<String>,
    /// Position in `command_history` while stepping through it with ↑ / ↓.
    history_pos: usize,
    /// What the menus were last built from (lists version, theme mode, blur, wrap, vim).
    menu_key: (u64, config::ThemeMode, bool, bool, bool),
    /// Fractional Ctrl+wheel distance not yet turned into a zoom step.
    zoom_acc: f32,
    tour_runs: u64,
    /// The MCP client a tool call runs for (its key), while it runs: the tabs it opens are its
    /// own, and it sees and moves only its own tabs and the user's. None: the user, or a call
    /// without a client (in-process), which sees every tab.
    acting: Option<String>,
    /// Ticks for tab ids and for when a tab was last used.
    clock: u64,
    /// A card (the tour card) being dragged by its header, and where it is meanwhile.
    card_grab: Option<cards::Grab>,
    card_live: Option<config::CardPos>,
    /// The size of the comparison area, the last time it was drawn (cards stay inside).
    main_size: std::rc::Rc<std::cell::Cell<gpui::Size<gpui::Pixels>>>,
    /// The clients whose connection ended; their tabs stay theirs until a new connection from
    /// the same folder takes them over.
    ended: std::collections::HashSet<String>,
    /// What the window knows of the MCP clients that called it, by key.
    clients: std::collections::HashMap<String, Client>,
    /// The once-a-second repaint of the agent status runs.
    status_clock: bool,
    /// What is kept while a tab (by id) is open: the request of a comparison handed over from
    /// the command line, whose command waits until the tab closes.
    held: Vec<(u64, Box<dyn std::any::Any>)>,
    _subs: Vec<gpui::Subscription>,
}

impl Workspace {
    pub(crate) fn new(request: Request, origin: Option<Origin>, args: Args, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let appearance_sub = cx.observe_window_appearance(window, |_, _, cx| {
            if state::settings(cx).theme_mode == config::ThemeMode::System {
                cx.defer(state::apply_appearance);
            }
        });
        let activation_sub = cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() && state::settings(cx).reload_on_focus {
                this.check_external_changes(cx);
            }
            if window.is_window_active() {
                annotations::poll(cx);
                // A branch switch outside changes the comparison of a file tab outside a list.
                for t in &this.tabs {
                    if let TabView::File(f) = &t.view {
                        f.update(cx, |f, cx| f.recheck_comparison(cx));
                    }
                }
            }
        });
        let state_sub = cx.observe_global::<state::AppState>(|this, cx| this.sync_menus(cx));
        let menu_bar = menu_bar::MenuBar::new(cx);
        let s = state::settings(cx);
        let menu_key = (state::lists_version(cx), s.theme_mode, s.blur, s.wrap_lines, s.vim_mode);
        let mut this = Self {
            tabs: Vec::new(),
            active: 0,
            args,
            menu_bar,
            command_line: None,
            command_return: None,
            command_history: Vec::new(),
            history_pos: 0,
            menu_key,
            zoom_acc: 0.0,
            tour_runs: 0,
            acting: None,
            clock: 0,
            card_grab: None,
            card_live: None,
            main_size: Default::default(),
            ended: Default::default(),
            clients: Default::default(),
            status_clock: false,
            held: Vec::new(),
            _subs: vec![appearance_sub, activation_sub, state_sub],
        };
        cx.default_global::<agent_status::Statuses>();
        this._subs.push(cx.observe_global::<agent_status::Statuses>(|this, cx| this.status_changed(cx)));
        this.status_changed(cx);
        if cx.has_global::<annotations::Notes>() {
            // Notes of the running tour changed (an agent added steps): read them again.
            this._subs.push(cx.observe_global::<annotations::Notes>(|this, cx| this.reload_tour(cx)));
        }
        this.open(request, origin, window, cx);
        this.start_review_clock(window, cx);
        // Debug builds: open a dialog at startup for screenshots (FASTDIFF_DEBUG_OPEN=settings|…).
        #[cfg(debug_assertions)]
        if let Ok(what) = std::env::var("FASTDIFF_DEBUG_OPEN") {
            let action: Box<dyn gpui::Action> = match what.as_str() {
                "settings" => Box::new(OpenSettings),
                "bookmarks" => Box::new(ManageBookmarks),
                "add-bookmark" => Box::new(AddBookmark),
                "shortcuts" => Box::new(ShowShortcuts),
                "inline" => Box::new(ToggleInline),
                "palette" => Box::new(CommandPalette),
                "annotations" => Box::new(ShowAnnotations),
                "review" => Box::new(ToggleReviewMode),
                "unread" => Box::new(OpenUnreadBuffer),
                "findings" => Box::new(OpenFindingsBuffer),
                "overview" => Box::new(ShowOverview),
                "reviews" => Box::new(ShowReviews),
                "review-menu" => Box::new(OpenMenu(3)),
                "view-menu" => Box::new(OpenMenu(2)),
                _ => Box::new(About),
            };
            cx.defer_in(window, move |_, window, cx| {
                cx.spawn_in(window, async move |_, cx| {
                    cx.background_executor().timer(std::time::Duration::from_millis(1500)).await;
                    let _ = cx.update(|window, cx| window.dispatch_action(action, cx));
                })
                .detach();
            });
        }
        this
    }

    fn sync_menus(&mut self, cx: &mut Context<Self>) {
        let s = state::settings(cx);
        let key = (state::lists_version(cx), s.theme_mode, s.blur, s.wrap_lines, s.vim_mode);
        if key != self.menu_key {
            self.menu_key = key;
            menus::install(cx);
            self.menu_bar.update(cx, |m, cx| m.reload(cx));
        }
        cx.notify();
    }

    /// Diff options for new file views: the settings, overridden by -w / -b on the command line.
    fn file_options(&self, cx: &App) -> fastdiff_core::DiffOptions {
        let mut o = state::settings(cx).diff_options();
        if self.args.ignore_all_space {
            o.whitespace = fastdiff_core::WhitespaceMode::All;
        } else if self.args.ignore_space_change {
            o.whitespace = fastdiff_core::WhitespaceMode::Change;
        }
        o
    }

    fn open(&mut self, request: Request, origin: Option<Origin>, window: &mut Window, cx: &mut Context<Self>) {
        let file_opts = self.file_options(cx);
        let tab = match request {
            Request::Start => {
                let view = cx.new(|cx| StartView::new(window, cx));
                let sub = cx.subscribe_in(&view, window, |this, _, ev: &StartEvent, window, cx| {
                    let StartEvent::Open(origin) = ev;
                    this.open_origin(origin.clone(), window, cx);
                });
                self._subs.push(sub);
                Tab::new("New comparison".into(), TabView::Start(view), None, None, None)
            }
            Request::Files { files, labels } => {
                let title = files
                    .iter()
                    .map(|f| {
                        let l = f.label();
                        l.rsplit(['/', '\\']).next().unwrap_or(&l).to_string()
                    })
                    .collect::<Vec<_>>()
                    .join(" ↔ ");
                let key = origin.clone();
                let view = cx.new(|cx| {
                    let mut v = FileDiffView::new(files, labels, file_opts, cx);
                    v.set_bookmark_key(key, None);
                    v
                });
                Tab::new(title.into(), TabView::File(view), origin.clone(), None, None)
            }
            Request::Trees(spec) => {
                let quick = self.args.quick;
                let key = origin.clone();
                let view = cx.new(|cx| TreeView::new(spec, key, quick, file_opts, window, cx));
                let sub = cx.subscribe_in(&view, window, |this, tree, ev: &TreeEvent, window, cx| match ev {
                    TreeEvent::OpenInTab { files, labels, origin, path } => {
                        this.open_file_tab(tree, files.clone(), labels.clone(), origin.clone(), path.clone(), window, cx)
                    }
                    TreeEvent::Previewed => this.show_preview(tree, window, cx),
                });
                self._subs.push(sub);
                let title = view.read(cx).title();
                Tab::new(title.into(), TabView::Tree(view.clone()), origin.clone(), Some(view), None)
            }
        };
        let owner = self.acting.clone();
        let tab = self.stamp(tab, owner);
        if let Some(o) = &origin {
            state::push_recent(cx, o.clone());
        }
        // Replace a lone start tab instead of stacking.
        if self.tabs.len() == 1
            && matches!(self.tabs[0].view, TabView::Start(_))
            && !matches!(tab.view, TabView::Start(_))
        {
            self.tabs.clear();
        }
        self.tabs.push(tab);
        self.active = self.tabs.len() - 1;
        self.tabs[self.active].view.focus(window, cx);
        window.set_window_title(&format!("{} — fastdiff", self.tabs[self.active].title));
        self.sync_tour_note(cx);
        cx.notify();
    }

    /// Keep a file of a folder or git comparison open in a tab of its own (middle click,
    /// Alt+Enter) and switch to it; the focus stays where it is, so the navigator goes on.
    #[allow(clippy::too_many_arguments)]
    fn open_file_tab(
        &mut self,
        tree: &Entity<TreeView>,
        files: Vec<FileSpec>,
        labels: Vec<String>,
        origin: Option<Origin>,
        path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(ix) = self.tabs.iter().position(|t| t.tree.as_ref() == Some(tree) && t.path.as_ref() == Some(&path)) {
            self.select_tab(ix, window, cx);
            return;
        }
        let file_opts = self.file_options(cx);
        let title = path.rsplit('/').next().unwrap_or(&path).to_string();
        let key = Some(path.clone());
        let roots = tree.read(cx).note_roots();
        let view = cx.new(|cx| {
            let mut v = FileDiffView::new(files, labels, file_opts, cx);
            v.set_bookmark_key(origin, key);
            v.set_note_roots(roots, cx);
            v
        });
        // No origin: the tab is not a stored comparison of its own (recent list, dedup).
        let ix = (self.active + 1).min(self.tabs.len());
        let tab = Tab::new(title.into(), TabView::File(view), None, Some(tree.clone()), Some(path));
        let tab = self.stamp(tab, self.tree_owner(tree));
        self.tabs.insert(ix, tab);
        self.select_tab(ix, window, cx);
    }

    /// A view of `tree` in a tab of its own (buffers); the same `key` again replaces that tab.
    fn add_tab_for_tree(&mut self, tree: &Entity<TreeView>, view: Entity<FileDiffView>, title: String, key: String, window: &mut Window, cx: &mut Context<Self>) {
        let focus = view.focus_handle(cx);
        let tab = Tab::new(title.into(), TabView::File(view), None, Some(tree.clone()), Some(key.clone()));
        let tab = self.stamp(tab, self.tree_owner(tree));
        let ix = match self.tabs.iter().position(|t| t.tree.as_ref() == Some(tree) && t.path.as_ref() == Some(&key)) {
            Some(ix) => {
                // The buffer is built again; a tour running in it stays.
                let tour = self.tabs[ix].tour.take();
                self.tabs[ix] = Tab { tour, ..tab };
                ix
            }
            None => {
                let ix = (self.active + 1).min(self.tabs.len());
                self.tabs.insert(ix, tab);
                ix
            }
        };
        self.select_tab(ix, window, cx);
        // A replaced tab keeps its index, so selecting it may not move the focus: the old
        // view is gone, and menu actions need a focused target.
        window.focus(&focus, cx);
    }

    /// Edit › Compare Selection with Clipboard: the clipboard on the left, the selected lines
    /// on the right, in a tab of their own.
    fn compare_with_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sel) = self.active_file_view(cx).and_then(|f| f.read(cx).selection_text()) else {
            window.push_notification("Select lines first (Shift+↓ or a drag in the line numbers).", cx);
            return;
        };
        let Some(clip) = cx.read_from_clipboard().and_then(|c| c.text()) else {
            window.push_notification("The clipboard has no text.", cx);
            return;
        };
        let mem = |label: &str, text: String| FileSpec::Memory { label: label.into(), bytes: std::sync::Arc::from(text.into_bytes()), syntax: None };
        let files = vec![mem("Clipboard", clip.to_string()), mem("Selection", sel)];
        self.open(Request::Files { files, labels: vec!["Clipboard".into(), "Selection".into()] }, None, window, cx);
    }

    /// Review › Overview: the overview in the comparison's own tab.
    pub fn show_overview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tree) = self.active_tree() else {
            window.push_notification("The overview works in folder and git comparisons.", cx);
            return;
        };
        // Analyze first: the review lists its files through the tree, which is busy below.
        let review = tree.read(cx).review.clone();
        review.update(cx, |r, cx| r.ensure_analysis(cx));
        let ws = cx.entity().downgrade();
        tree.update(cx, |t, cx| t.show_overview(ws, cx));
    }

    /// Show a file of the active comparison at a line (pane 0 old, 1 new).
    pub fn reveal_in_comparison(&mut self, path: String, pane: usize, line: u32, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tree) = self.active_tree() else { return };
        let from = self.active_location(cx);
        tree.update(cx, |t, cx| t.reveal_definition(from, path, pane, line, window, cx));
    }

    /// The navigator previews another file: show the comparison's own tab (keeping the focus).
    fn show_preview(&mut self, tree: &Entity<TreeView>, window: &mut Window, cx: &mut Context<Self>) {
        let ix = self.tree_tab(tree, cx);
        self.select_tab(ix, window, cx);
        cx.notify();
    }

    /// The comparison's own tab. Closed while files kept from it are still open, it comes
    /// back in front of the first of them.
    fn tree_tab(&mut self, tree: &Entity<TreeView>, cx: &App) -> usize {
        if let Some(ix) = self.tabs.iter().position(|t| matches!(&t.view, TabView::Tree(v) if v == tree)) {
            return ix;
        }
        let ix = self.tabs.iter().position(|t| t.tree.as_ref() == Some(tree)).unwrap_or(self.tabs.len());
        let t = tree.read(cx);
        let tab = Tab::new(t.title().into(), TabView::Tree(tree.clone()), t.origin().cloned(), Some(tree.clone()), None);
        let tab = self.stamp(tab, self.tree_owner(tree));
        self.tabs.insert(ix, tab);
        if ix <= self.active {
            self.active += 1;
        }
        ix
    }

    /// The navigator beside the active tab, if it belongs to a folder or git comparison.
    pub fn active_tree(&self) -> Option<Entity<TreeView>> {
        self.tabs.get(self.active).and_then(|t| t.tree.clone())
    }

    pub fn active_title(&self) -> String {
        self.tabs.get(self.active).map(|t| t.title.to_string()).unwrap_or_default()
    }

    // --- Tabs of MCP clients ----------------------------------------------------------------

    /// `tab` with an id, owned by `owner`, used now.
    fn stamp(&mut self, mut tab: Tab, owner: Option<String>) -> Tab {
        self.clock += 1;
        tab.id = self.clock;
        tab.used = self.clock;
        tab.owner = owner;
        tab
    }

    /// The id of the active tab.
    pub(crate) fn active_tab_id(&self) -> Option<u64> {
        self.tabs.get(self.active).map(|t| t.id)
    }

    /// Whether the active tab is a start tab (no comparison).
    pub(crate) fn active_is_start(&self) -> bool {
        self.tabs.get(self.active).is_some_and(|t| matches!(t.view, TabView::Start(_)))
    }

    /// Keep `held` while tab `id` is open. It is dropped when the tab closes, or the window.
    pub(crate) fn hold_while_open(&mut self, id: u64, held: Box<dyn std::any::Any>) {
        if self.tabs.iter().any(|t| t.id == id) {
            self.held.push((id, held));
        }
    }

    /// Drop what was held for tabs that are gone.
    fn release_held(&mut self) {
        let open: std::collections::HashSet<u64> = self.tabs.iter().map(|t| t.id).collect();
        self.held.retain(|(id, _)| open.contains(id));
    }

    /// Who owns a new tab of comparison `tree`: whoever owns the comparison.
    fn tree_owner(&self, tree: &Entity<TreeView>) -> Option<String> {
        match self.tabs.iter().find(|t| t.tree.as_ref() == Some(tree)) {
            Some(t) => t.owner.clone(),
            None => self.acting.clone(),
        }
    }

    /// Whether the client acting now may see and use tab `ix`.
    fn visible(&self, ix: usize) -> bool {
        self.tabs.get(ix).is_some_and(|t| sees(self.acting.as_deref(), t))
    }

    /// The tab the acting client's tools work on: the active one if it may use it, else its
    /// most recently used own tab.
    fn target(&self) -> Option<usize> {
        if self.visible(self.active) {
            return Some(self.active);
        }
        let key = self.acting.as_deref()?;
        (0..self.tabs.len()).filter(|&i| self.tabs[i].owner.as_deref() == Some(key)).max_by_key(|&i| self.tabs[i].used)
    }

    /// Before a tool works on the current tab: bring the acting client's target tab forward.
    /// A client without a tab it may use takes over a tab of an ended session from its folder
    /// (the one in front, else the most recently used): a session that connected again.
    pub(crate) fn focus_target(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut target = self.target();
        if target.is_none() {
            let ix = Some(self.active)
                .filter(|&i| self.adoptable(i))
                .or_else(|| (0..self.tabs.len()).filter(|&i| self.adoptable(i)).max_by_key(|&i| self.tabs[i].used));
            if let Some(ix) = ix {
                self.adopt(ix);
                target = Some(ix);
            }
        }
        if let Some(ix) = target.filter(|&ix| ix != self.active) {
            self.activate(ix, window, cx);
        }
    }

    /// Whether the acting client may take over tab `ix`: the tab of a session whose connection
    /// ended, from the same folder, and the acting client came after that end.
    fn adoptable(&self, ix: usize) -> bool {
        let Some(me) = self.acting.as_deref().and_then(|k| self.clients.get(k)) else { return false };
        let Some(old) = self.tabs.get(ix).and_then(|t| t.owner.as_deref()).filter(|o| self.ended.contains(*o)) else { return false };
        let Some(old) = self.clients.get(old) else { return false };
        me.cwd.is_some() && me.cwd == old.cwd && old.ended_at.is_some_and(|end| me.since > end)
    }

    /// The acting client takes over tab `ix`, with the other tabs of its comparison and the
    /// ended session's tour in them.
    fn adopt(&mut self, ix: usize) {
        let (Some(new), Some(old)) = (self.acting.clone(), self.tabs.get(ix).and_then(|t| t.owner.clone())) else { return };
        let tree = self.tabs[ix].tree.clone();
        for (i, t) in self.tabs.iter_mut().enumerate() {
            let same = i == ix || (tree.is_some() && t.tree == tree);
            if same && t.owner.as_deref() == Some(old.as_str()) {
                t.owner = Some(new.clone());
                if let Some(tour) = t.tour.as_mut().filter(|x| x.owner.as_deref() == Some(old.as_str())) {
                    tour.owner = Some(new.clone());
                }
            }
        }
        self.prune_clients();
    }

    /// A tool call of the MCP client `owner` (its key; None: a call without a client) starts.
    pub(crate) fn begin_call(&mut self, owner: Option<String>) {
        self.acting = owner;
    }

    /// The call ended: the active tab, if the client's own, counts as used by it.
    pub(crate) fn end_call(&mut self) {
        if let Some(key) = self.acting.take()
            && let Some(tab) = self.tabs.get_mut(self.active)
            && tab.owner.as_deref() == Some(key.as_str())
        {
            self.clock += 1;
            tab.used = self.clock;
        }
    }

    /// The connection of client `key` ended. Its tabs stay its own (and foreign to others).
    pub(crate) fn connection_ended(&mut self, key: &str) {
        if self.tabs.iter().any(|t| t.owner.as_deref() == Some(key)) {
            self.ended.insert(key.to_string());
            self.clock += 1;
            let now = self.clock;
            self.clients.entry(key.to_string()).or_default().ended_at = Some(now);
        } else {
            self.clients.remove(key);
        }
    }

    /// Whether tabs of client `key` are left from a connection that ended.
    #[cfg(test)]
    pub(crate) fn owner_ended(&self, key: &str) -> bool {
        self.ended.contains(key)
    }

    /// Client `key` makes a call: remember its name, folder and label.
    pub(crate) fn register_client(&mut self, key: &str, name: Option<String>, cwd: Option<PathBuf>, label: Option<String>, cx: &mut Context<Self>) {
        if !self.clients.contains_key(key) {
            self.clock += 1;
            let since = self.clock;
            self.clients.insert(key.to_string(), Client { since, ..Default::default() });
        }
        let Some(c) = self.clients.get_mut(key) else { return };
        let before = c.label();
        if name.is_some() {
            c.name = name;
        }
        if cwd.is_some() {
            c.cwd = cwd;
        }
        // An empty label leaves the one before (or the folder's name).
        if let Some(l) = label.as_deref().and_then(clean_label) {
            c.label = Some(l);
        }
        if c.label() != before {
            cx.notify();
        }
    }

    /// Forget ended clients that own no tab any more.
    fn prune_clients(&mut self) {
        let owners: std::collections::HashSet<&str> = self.tabs.iter().filter_map(|t| t.owner.as_deref()).collect();
        let gone: Vec<String> = self.ended.iter().filter(|k| !owners.contains(k.as_str())).cloned().collect();
        for k in gone {
            self.ended.remove(&k);
            self.clients.remove(&k);
        }
    }

    /// The short session id of client `key` (`s-` and 6 characters), shown in the tooltip of its
    /// tabs and with its status. None when the window doesn't know it or it has no session (its
    /// key is its name).
    pub(crate) fn client_session(&self, key: &str) -> Option<String> {
        let c = self.clients.get(key)?;
        (c.name.as_deref() != Some(key) && key != "agent").then(|| agent_status::short_session(key))
    }

    /// The label of client `key`, shown on its tabs and with its status.
    pub(crate) fn client_label(&self, key: &str) -> Option<String> {
        self.clients.get(key).and_then(Client::label)
    }

    /// The label of the client that owns tab `ix`; None for the user's tabs.
    fn tab_label(&self, ix: usize) -> Option<String> {
        self.tabs.get(ix).and_then(|t| t.owner.as_deref()).and_then(|o| self.client_label(o))
    }

    /// The tour of the active tab.
    pub(crate) fn active_tour(&self) -> Option<&tour::Tour> {
        self.tabs.get(self.active)?.tour.as_ref()
    }

    /// The review of tab `ix` (its comparison's, or a file tab's).
    fn tab_review(&self, ix: usize, cx: &App) -> Option<Entity<review::Review>> {
        if let Some(t) = self.tabs.get(ix).and_then(|t| t.tree.as_ref()) {
            return Some(t.read(cx).review.clone());
        }
        self.tab_file_view(ix, cx).and_then(|f| f.read(cx).review().cloned())
    }

    /// For `get_view`: the review of the acting client's target tab.
    pub(crate) fn target_review(&self, cx: &App) -> Option<Entity<review::Review>> {
        self.target().and_then(|ix| self.tab_review(ix, cx))
    }

    /// Whether the acting client may see bookmark `b`: one of a comparison it may see, or
    /// under its folders or repository.
    pub(crate) fn bookmark_visible(&self, b: &Bookmark, cx: &App) -> bool {
        if self.acting.is_none() {
            return true;
        }
        let mut roots: Vec<PathBuf> = Vec::new();
        for t in self.tabs.iter().filter(|t| sees(self.acting.as_deref(), t)) {
            if t.origin.as_ref() == Some(&b.origin) {
                return true;
            }
            if let Some(tree) = &t.tree {
                roots.extend(tree.read(cx).note_dirs());
            }
            if let Some(o) = &t.origin {
                roots.extend(o.paths.iter().map(PathBuf::from).filter(|p| p.is_absolute()));
                roots.extend(o.repo.clone());
            }
        }
        let mut places = b.origin.paths.iter().map(PathBuf::from).chain(b.origin.repo.clone());
        places.any(|p| p.is_absolute() && roots.iter().any(|r| p.starts_with(r)))
    }

    /// For agents (MCP `get_view`): the tabs and what the acting client's target tab shows.
    /// Tabs of other clients appear without anything about them.
    pub fn view_info(&self, cx: &App) -> serde_json::Value {
        let tabs: Vec<_> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(i, t)| {
                if sees(self.acting.as_deref(), t) {
                    let mut v = serde_json::json!({ "title": t.title.to_string(), "active": i == self.active, "file": t.path });
                    if let Some(label) = self.tab_label(i) {
                        v["label"] = label.into();
                    }
                    // The comparison's id, which the annotation and review tools take.
                    if let (Some(r), Some(store)) = (self.tab_review(i, cx), annotations::store(cx))
                        && let Some(id) = crate::mcp::known_comparison_id(&store, &r.read(cx).key, &r.read(cx).label)
                    {
                        v["comparison"] = id.into();
                    }
                    v
                } else {
                    serde_json::json!({ "title": "another session", "active": i == self.active, "foreign": true })
                }
            })
            .collect();
        let target = self.target();
        let tree = target.and_then(|ix| self.tabs[ix].tree.clone()).map(|t| {
            let t = t.read(cx);
            serde_json::json!({
                "folders": t.note_dirs(),
                "selected_file": t.here(cx).map(|(p, _)| p),
            })
        });
        let tour = target.and_then(|ix| self.tabs[ix].tour.as_ref()).map(|t| {
            serde_json::json!({ "topic": t.topic, "step": t.index + 1, "steps": t.steps.len(), "annotation": t.current().map(|a| a.id) })
        });
        let bookmarks: Vec<_> = state::bookmarks(cx)
            .iter()
            .filter(|b| self.bookmark_visible(b, cx))
            .map(|b| serde_json::json!({ "id": b.id, "name": b.name, "file": b.file, "line": b.line + 1 }))
            .collect();
        serde_json::json!({
            "tabs": tabs,
            "tour": tour,
            "bookmarks": bookmarks,
            "comparison": tree,
            "file": target.and_then(|ix| self.tab_file_view(ix, cx)).map(|f| f.read(cx).view_info()),
        })
    }

    /// The file and cursor of the active tab, for the go to definition jump list.
    fn active_location(&self, cx: &App) -> Option<(String, Option<(usize, u32)>)> {
        let tab = self.tabs.get(self.active)?;
        match &tab.view {
            TabView::Tree(t) => t.read(cx).here(cx),
            TabView::File(f) => {
                let pos = f.read(cx).cursor_location().map(|(p, l, _)| (p, l));
                Some((tab.path.clone()?, pos))
            }
            TabView::Start(_) => None,
        }
    }

    /// Show annotation `a`: in an open comparison that has its file, else on its own
    /// (`new_tab`: in a tab of its own).
    pub fn goto_annotation(&mut self, a: &fastdiff_annotations::Annotation, new_tab: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.goto_location(&a.path, a.side, a.line, new_tab, window, cx);
    }

    /// Show `path` (absolute, on disk) at `line` (1-based) on `side`: in an open comparison that
    /// has the file, else on its own. Returns the title of the tab it shows in.
    pub fn goto_location(
        &mut self,
        path: &std::path::Path,
        side: Option<fastdiff_annotations::Side>,
        line: u32,
        new_tab: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> String {
        let a = fastdiff_annotations::Annotation {
            id: 0,
            comparison: String::new(),
            path: fastdiff_annotations::normalize_path(path).unwrap_or_else(|_| path.to_path_buf()),
            side,
            line,
            end_line: line,
            anchor: String::new(),
            body: String::new(),
            kind: Default::default(),
            author: String::new(),
            topic: None,
            created: 0,
            updated: 0,
            resolved: false,
            step: None,
        };
        let a = &a;
        let line = a.line.saturating_sub(1);
        // The active comparison first, then the other tabs (those the acting client may use).
        let mut order: Vec<usize> = (0..self.tabs.len()).filter(|&i| self.visible(i)).collect();
        order.sort_by_key(|&i| i != self.active);
        for i in order {
            let Some(tree) = self.tabs[i].tree.clone() else { continue };
            let Some((rel, pane)) = tree.read(cx).rel_path(&a.path, a.side) else { continue };
            if !matches!(self.tabs[i].view, TabView::Tree(_)) && self.tabs[i].path.as_deref() != Some(rel.as_str()) && !new_tab {
                // A kept tab of another file: use the comparison's own tab.
                let ix = self.tree_tab(&tree, cx);
                self.select_tab(ix, window, cx);
            } else {
                self.select_tab(i, window, cx);
            }
            if new_tab {
                self.open_tab_at(&rel, pane, line, window, cx);
            } else if let Some(TabView::File(f)) = self.tabs.get(self.active).map(|t| &t.view) {
                let f = f.clone();
                f.update(cx, |f, cx| f.goto_line(pane, line, cx));
                window.focus(&f.focus_handle(cx), cx);
            } else {
                tree.update(cx, |t, cx| t.reveal(rel, Some((pane, line)), cx));
                let t = tree.clone();
                cx.defer_in(window, move |_, window, cx| {
                    if let Some(f) = t.read(cx).file_view() {
                        window.focus(&f.focus_handle(cx), cx);
                    }
                });
            }
            return self.active_title();
        }
        self.show_file(&a.path, Some(line), window, cx);
        self.active_title()
    }

    /// One file on its own at `line` (0-based): in a git repository its changes against HEAD
    /// (only this file listed), else the file alone.
    pub fn show_file(&mut self, file: &std::path::Path, line: Option<u32>, window: &mut Window, cx: &mut Context<Self>) {
        let repo = fastdiff_git::Repo::discover(file.parent().unwrap_or(file)).ok().and_then(|r| r.workdir().map(|w| (r, w)));
        if let Some((_, workdir)) = repo {
            let args = Args { repo: Some(workdir.clone()), ..Default::default() };
            if let Ok(req @ Request::Trees(_)) = cli::resolve_in(&args, &workdir) {
                let origin = cli::origin_in(&args, &workdir);
                self.open_origin_request(req, origin, window, cx);
                if let (Some(tree), Ok(rel)) = (self.active_tree(), file.strip_prefix(&workdir)) {
                    let rel = rel.to_string_lossy().replace('\\', "/");
                    let pane = 1;
                    tree.update(cx, |t, cx| {
                        t.set_only_why(Some(vec![rel.clone()]), "(showing the file you opened)", cx);
                        t.reveal(rel, line.map(|l| (pane, l)), cx);
                    });
                }
                return;
            }
        }
        let files = vec![FileSpec::Path(file.to_path_buf()), FileSpec::Path(file.to_path_buf())];
        self.open(Request::Files { files, labels: Vec::new() }, None, window, cx);
        if let (Some(f), Some(l)) = (self.active_file_view(cx), line) {
            f.update(cx, |f, cx| f.goto_line(1, l, cx));
        }
    }

    /// The tab showing `origin` that the acting client may use. Else one of an ended session
    /// from its folder, which it takes over (a session that connected again shows its
    /// comparison again).
    fn origin_tab(&mut self, origin: &Origin) -> Option<usize> {
        let shows = |w: &Self, i: usize| w.tabs[i].origin.as_ref() == Some(origin);
        if let Some(ix) = (0..self.tabs.len()).find(|&i| shows(self, i) && self.visible(i)) {
            return Some(ix);
        }
        let ix = (0..self.tabs.len()).find(|&i| shows(self, i) && self.adoptable(i))?;
        self.adopt(ix);
        Some(ix)
    }

    /// Open `req` for `origin`, or switch to the tab that already shows it (never to one of
    /// another client: that one gets a tab of its own).
    pub fn open_origin_request(&mut self, req: Request, origin: Origin, window: &mut Window, cx: &mut Context<Self>) {
        match self.origin_tab(&origin) {
            Some(ix) => self.activate(ix, window, cx),
            None => self.open(req, Some(origin), window, cx),
        }
    }

    // --- Tours ------------------------------------------------------------------------------

    /// Start the tour of `topic` in project `root` at `step` (1-based; default the first).
    /// Without a root: the project of the target tab's comparison if the tour is there, else
    /// the project of the newest step. The tour belongs to the tab that shows its step; one
    /// tour per client (the user is one too). Returns (step, steps, whether it replaced the
    /// tour of another client in its tab).
    pub fn start_tour(
        &mut self,
        topic: &str,
        root: Option<std::path::PathBuf>,
        step: Option<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(usize, usize, bool)> {
        let root = root.or_else(|| {
            let tree = self.target().and_then(|ix| self.tabs[ix].tree.clone());
            let dirs = tree.map(|t| t.read(cx).note_dirs()).unwrap_or_default();
            dirs.iter()
                .map(|d| annotations::project_root(d))
                .find(|r| !tour::steps(topic, Some(r), cx).is_empty())
                .or_else(|| {
                    let all = tour::steps(topic, None, cx);
                    all.iter().max_by_key(|a| a.updated).map(|a| annotations::project_root(&a.path))
                })
        });
        let steps = tour::steps(topic, root.as_deref(), cx);
        if steps.is_empty() {
            window.push_notification(format!("The topic {topic} has no tour steps."), cx);
            return None;
        }
        let index = step.and_then(|s| steps.iter().position(|a| a.step >= Some(s))).unwrap_or(0);
        let owner = self.acting.clone();
        for t in &mut self.tabs {
            if t.tour.as_ref().is_some_and(|x| x.owner == owner) {
                t.tour = None;
            }
        }
        self.tour_runs += 1;
        let n = steps.len();
        let home = self.target().map(|ix| self.tabs[ix].id);
        let tour = tour::Tour { topic: topic.to_string(), root, steps, index, run: self.tour_runs, owner };
        let replaced = self.show_tour_step(tour, home, window, cx);
        Some((index + 1, n, replaced))
    }

    /// Next / Back in the tour of the active tab.
    pub fn tour_step(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get_mut(self.active) else { return };
        let home = tab.id;
        let Some(t) = &mut tab.tour else { return };
        let next = (t.index as isize + delta).clamp(0, t.steps.len() as isize - 1) as usize;
        if next != t.index {
            t.index = next;
            if let Some(tour) = tab.tour.take() {
                self.show_tour_step(tour, Some(home), window, cx);
            }
        }
    }

    /// Close the tour of the active tab.
    pub fn close_tour(&mut self, cx: &mut Context<Self>) {
        if let Some(t) = self.tabs.get_mut(self.active) {
            t.tour = None;
        }
        self.sync_tour_note(cx);
        cx.notify();
    }

    /// Show the step `tour` is at, and keep the tour in the tab that shows it. The step goes
    /// only to tabs the tour's client may use; if none shows it, the tour stays in tab `home`.
    /// A tab holds one tour: true if this one replaced the tour of another client there.
    fn show_tour_step(&mut self, tour: tour::Tour, home: Option<u64>, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if let Some(a) = tour.current().cloned() {
            let acting = std::mem::replace(&mut self.acting, tour.owner.clone());
            self.goto_annotation(&a, false, window, cx);
            self.acting = acting;
        }
        let ix = match self.tabs.get(self.active) {
            Some(t) if sees(tour.owner.as_deref(), t) => Some(self.active),
            _ => home.and_then(|id| self.tabs.iter().position(|t| t.id == id)),
        };
        let mut replaced = false;
        if let Some(ix) = ix {
            replaced = self.tabs[ix].tour.as_ref().is_some_and(|t| t.owner != tour.owner);
            self.tabs[ix].tour = Some(tour);
        }
        self.sync_tour_note(cx);
        cx.notify();
        replaced
    }

    /// The note of the active tab's tour is the one marked in the file view.
    fn sync_tour_note(&self, cx: &mut App) {
        annotations::set_tour_note(self.active_tour().and_then(|t| t.current()).map(|a| a.id), cx);
    }

    /// The notes changed: read the steps of every tab's tour again.
    fn reload_tour(&mut self, cx: &mut Context<Self>) {
        let mut any = false;
        for tab in &mut self.tabs {
            let Some(t) = &mut tab.tour else { continue };
            any = true;
            let current = t.current().map(|a| a.id);
            t.steps = tour::steps(&t.topic, t.root.as_deref(), cx);
            if t.steps.is_empty() {
                tab.tour = None;
            } else if let Some(i) = current.and_then(|id| t.steps.iter().position(|a| a.id == id)) {
                t.index = i;
            } else {
                t.index = t.index.min(t.steps.len() - 1);
            }
        }
        if any {
            self.sync_tour_note(cx);
            cx.notify();
        }
    }

    /// The folders on disk of the open comparisons.
    fn open_dirs(&self, cx: &App) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = self.tabs.iter().filter_map(|t| t.tree.as_ref()).flat_map(|t| t.read(cx).note_dirs()).collect();
        dirs.dedup();
        dirs
    }

    /// Focus the file list beside the active tab.
    fn focus_list(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(t) = self.active_tree() {
            window.focus(&t.focus_handle(cx), cx);
        }
    }

    /// Focus the comparison of the active tab (from the file list: Ctrl+W l, Alt+1).
    fn focus_comparison(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(f) = self.active_file_view(cx) {
            window.focus(&f.focus_handle(cx), cx);
        }
    }

    /// Alt+1: from the comparison to the file list and back.
    fn focus_navigation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(t) = self.active_tree() else { return };
        if t.focus_handle(cx).contains_focused(window, cx) {
            self.focus_comparison(window, cx);
        } else {
            self.focus_list(window, cx);
        }
    }

    /// J / K in the file list: scroll the comparison of the active tab.
    fn scroll_preview(&mut self, rows: f32, cx: &mut Context<Self>) {
        if let Some(f) = self.active_file_view(cx) {
            f.update(cx, |f, cx| f.scroll_by(rows, cx));
        }
    }

    /// Open a stored comparison, or switch to its tab if it is already open.
    fn open_origin(&mut self, origin: Origin, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if let Some(ix) = self.origin_tab(&origin) {
            self.activate(ix, window, cx);
            return true;
        }
        match cli::resolve_origin(&origin) {
            Ok(Request::Start) => false,
            Ok(req) => {
                self.open(req, Some(origin), window, cx);
                true
            }
            Err(e) => {
                let msg = format!("Cannot open {}: {e:#}", origin.describe());
                window.push_notification(msg, cx);
                false
            }
        }
    }

    /// Open the paths the user picked; one directory inside a git repository shows its
    /// uncommitted changes.
    fn open_paths(&mut self, paths: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        let paths: Vec<String> = paths.into_iter().map(|p| p.display().to_string()).collect();
        match paths.len() {
            0 => {}
            1 if !std::path::Path::new(&paths[0]).is_dir() => {
                self.open(Request::Start, None, window, cx);
                if let Some(Tab { view: TabView::Start(v), .. }) = self.tabs.last() {
                    v.update(cx, |v, cx| v.prefill(&paths, window, cx));
                }
            }
            n if n <= 3 => {
                let origin = cli::origin(&Args { paths: paths.clone(), ..Default::default() });
                if !self.open_origin(origin, window, cx) && paths.len() == 1 {
                    self.open(Request::Start, None, window, cx);
                    if let Some(Tab { view: TabView::Start(v), .. }) = self.tabs.last() {
                        v.update(cx, |v, cx| v.prefill(&paths, window, cx));
                    }
                }
            }
            _ => window.push_notification("Pick at most three files or folders.", cx),
        }
    }

    fn prompt_open(&mut self, files: bool, multiple: bool, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files,
            directories: !files,
            multiple,
            prompt: Some(if files { "Compare".into() } else { "Compare folders".into() }),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                let _ = this.update_in(cx, |this, window, cx| this.open_paths(paths, window, cx));
            }
        })
        .detach();
    }

    /// Switch to tab `ix` and focus it.
    fn activate(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix < self.tabs.len() {
            self.select_tab(ix, window, cx);
            self.tabs[ix].view.focus(window, cx);
        }
    }

    /// Switch to tab `ix`, leaving the focus where it is.
    fn select_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix < self.tabs.len() {
            // Focus in the tab that goes away would be left on a view no longer on screen,
            // where keys and menu actions reach nothing: it moves along to the new tab.
            let had_focus = ix != self.active && self.active_file_view(cx).is_some_and(|f| f.focus_handle(cx).contains_focused(window, cx));
            self.active = ix;
            if had_focus {
                match self.active_file_view(cx) {
                    Some(f) => window.focus(&f.focus_handle(cx), cx),
                    None => self.focus_list(window, cx),
                }
            }
            window.set_window_title(&format!("{} — fastdiff", self.tabs[ix].title));
            // A tour pauses while another tab is active and goes on when its tab comes back.
            self.sync_tour_note(cx);
            cx.notify();
        }
    }

    /// Close tab `ix`, only that one: files kept open from a comparison stay when its own tab
    /// closes (the navigator brings that back).
    fn close(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix >= self.tabs.len() {
            return;
        }
        let active_closed = ix == self.active;
        let new_active = if ix < self.active { self.active - 1 } else { self.active };
        let pos = ix;
        self.tabs.remove(ix);
        self.prune_clients();
        self.release_held();
        if self.tabs.is_empty() {
            // The last tab: a new comparison instead of closing the window (Ctrl+Q quits).
            self.open(Request::Start, None, window, cx);
            return;
        }
        if active_closed {
            // Like a browser: the tab that took the closed one's place, else the last.
            self.activate(pos.min(self.tabs.len() - 1), window, cx);
        } else {
            self.select_tab(new_active, window, cx);
        }
    }

    /// Drag and drop in the tab bar: tab `from` takes the place of tab `to`.
    fn move_tab(&mut self, from: usize, to: usize, cx: &mut Context<Self>) {
        if from == to || from >= self.tabs.len() || to >= self.tabs.len() {
            return;
        }
        let tab = self.tabs.remove(from);
        self.tabs.insert(to, tab);
        self.active = if self.active == from {
            to
        } else if from < self.active && self.active <= to {
            self.active - 1
        } else if to <= self.active && self.active < from {
            self.active + 1
        } else {
            self.active
        };
        cx.notify();
    }

    /// gD, Ctrl+Enter in the find dialog: `path` of the active comparison in a tab of its own,
    /// at `line` of file pane `pane`, focused.
    fn open_tab_at(&mut self, path: &str, pane: usize, line: u32, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tree) = self.active_tree() else { return };
        let Some((files, labels, path, origin)) = tree.read(cx).kept_file(path) else {
            window.push_notification(format!("{path} is not in this comparison."), cx);
            return;
        };
        self.open_file_tab(&tree, files, labels, origin, path, window, cx);
        if let Some(f) = self.active_file_view(cx) {
            f.update(cx, |f, cx| f.goto_line(pane, line, cx));
            window.focus(&f.focus_handle(cx), cx);
        }
    }

    // --- Vim command line ------------------------------------------------------------------

    fn open_command_line(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.command_return = window.focused(cx);
        let input = cx.new(|cx| InputState::new(window, cx));
        let sub = cx.subscribe_in(&input, window, |this, input, ev: &InputEvent, window, cx| match ev {
            InputEvent::PressEnter { .. } => {
                let cmd = input.read(cx).value().to_string();
                this.close_command_line(window, cx);
                this.run_command(&cmd, window, cx);
            }
            InputEvent::Blur if this.command_line.is_some() => {
                this.command_line = None;
                cx.notify();
            }
            _ => {}
        });
        self._subs.push(sub);
        input.update(cx, |i, cx| i.focus(window, cx));
        self.command_line = Some(input);
        self.history_pos = self.command_history.len();
        cx.notify();
    }

    fn close_command_line(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.command_line = None;
        if let Some(f) = self.command_return.take() {
            window.focus(&f, cx);
        }
        cx.notify();
    }

    /// ↑ / ↓ in the command line: earlier commands.
    fn command_history_step(&mut self, back: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(input) = self.command_line.clone() else { return };
        let n = self.command_history.len();
        self.history_pos = if back { self.history_pos.saturating_sub(1) } else { (self.history_pos + 1).min(n) };
        let text = self.command_history.get(self.history_pos).cloned().unwrap_or_default();
        input.update(cx, |i, cx| i.set_value(text, window, cx));
    }

    /// Run a vim command line command (without the `:`).
    fn run_command(&mut self, cmd: &str, window: &mut Window, cx: &mut Context<Self>) {
        let cmd = cmd.trim().trim_start_matches(':').trim();
        if cmd.is_empty() {
            return;
        }
        if self.command_history.last().map(String::as_str) != Some(cmd) {
            self.command_history.push(cmd.to_string());
        }
        match command::parse(cmd) {
            Ok(command::Command::Nothing) => {}
            Ok(command::Command::CloseTab) => self.close(self.active, window, cx),
            Ok(command::Command::Quit) => cx.quit(),
            Ok(command::Command::Line(line)) => {
                if let Some(f) = self.active_file_view(cx) {
                    f.update(cx, |f, cx| f.goto_file_line(line, cx));
                }
            }
            Ok(command::Command::Tab(step)) => {
                let n = self.tabs.len().max(1) as isize;
                let ix = match step {
                    command::TabStep::Next => (self.active as isize + 1).rem_euclid(n),
                    command::TabStep::Prev => (self.active as isize - 1).rem_euclid(n),
                    command::TabStep::First => 0,
                    command::TabStep::Last => n - 1,
                };
                self.activate(ix as usize, window, cx);
            }
            Ok(command::Command::Action(a)) => window.dispatch_action(a, cx),
            Ok(command::Command::NoHighlight) => {
                if let Some(f) = self.active_file_view(cx) {
                    f.update(cx, |f, cx| f.clear_search(cx));
                }
            }
            Ok(command::Command::Review(on)) => self.set_review_mode(on, window, cx),
            Ok(command::Command::Wrap(on)) => state::update_settings(cx, |s| {
                s.wrap_lines = on.unwrap_or(!s.wrap_lines);
            }),
            Err(msg) => window.push_notification(msg, cx),
        }
    }

    fn render_command_line(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let input = self.command_line.clone()?;
        let theme = cx.theme();
        Some(
            h_flex()
                .key_context("CommandLine")
                .flex_none()
                .gap_1()
                .px_2()
                .py_1()
                .border_t_1()
                .border_color(theme.border)
                .bg(theme.background)
                .font_family(theme.mono_font_family.clone())
                .child(":")
                .child(Input::new(&input).appearance(false).small()),
        )
    }

    fn step_file(&mut self, forward: bool, cx: &mut Context<Self>) {
        if let Some(tree) = self.active_tree() {
            tree.update(cx, |t, cx| t.step_file(forward, cx));
        }
    }

    /// The file view of the active tab (directly or inside a tree comparison).
    pub fn active_file_view(&self, cx: &App) -> Option<Entity<FileDiffView>> {
        self.tab_file_view(self.active, cx)
    }

    /// The file view of tab `ix`.
    fn tab_file_view(&self, ix: usize, cx: &App) -> Option<Entity<FileDiffView>> {
        match self.tabs.get(ix).map(|t| &t.view) {
            Some(TabView::File(f)) => Some(f.clone()),
            Some(TabView::Tree(t)) => t.read(cx).file_view().cloned(),
            _ => None,
        }
    }

    /// Reload files of the active tab that changed on disk (on window activation).
    fn check_external_changes(&mut self, cx: &mut Context<Self>) {
        if let Some(f) = self.active_file_view(cx) {
            f.update(cx, |f, cx| f.check_external_changes(cx));
        }
    }

    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A buffer is built again from its source: the Unread buffer drops what you read since.
        if let Some(TabView::File(f)) = self.tabs.get(self.active).map(|t| &t.view)
            && let Some(source) = f.read(cx).buffer().map(|b| b.source.clone())
        {
            self.open_buffer(source, window, cx);
            return;
        }
        match self.tabs.get(self.active).map(|t| &t.view) {
            Some(TabView::Tree(t)) => t.update(cx, |t, cx| t.refresh(cx)),
            Some(TabView::File(f)) => f.update(cx, |f, cx| f.reload(cx)),
            _ => {}
        }
    }

    fn add_bookmark(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let draft = self.active_file_view(cx).and_then(|f| f.read(cx).bookmark_draft());
        match draft {
            Some(d) => bookmarks::open_add(d, window, cx),
            None => window.push_notification("Open a file comparison to add a bookmark.", cx),
        }
    }

    /// Vim `m{a-z}`: a bookmark named after the letter on the cursor line (replacing the
    /// letter's previous one).
    fn set_mark(&mut self, mark: char, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut b) = self.active_file_view(cx).and_then(|f| f.read(cx).bookmark_draft()) else {
            window.push_notification("Marks need a file comparison.", cx);
            return;
        };
        b.mark = Some(mark);
        let name = b.name.clone();
        state::update_bookmarks(cx, |list| {
            list.retain(|x| x.mark != Some(mark));
            list.push(b);
        });
        window.push_notification(format!("Mark '{mark} set at {name}"), cx);
    }

    fn jump_mark(&mut self, mark: char, window: &mut Window, cx: &mut Context<Self>) {
        match state::bookmarks(cx).iter().find(|b| b.mark == Some(mark)).cloned() {
            Some(b) => self.goto_bookmark(&b, window, cx),
            None => window.push_notification(format!("Mark '{mark} is not set"), cx),
        }
    }

    fn goto_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.active_tree() {
            Some(t) => goto_file::open(t, window, cx),
            _ => window.push_notification("Go to File works in folder and git comparisons.", cx),
        }
    }

    fn find_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.active_file_view(cx) {
            Some(f) => search::open(f, window, cx),
            None => window.push_notification("Open a file comparison to search it.", cx),
        }
    }

    pub fn goto_bookmark(&mut self, b: &Bookmark, window: &mut Window, cx: &mut Context<Self>) {
        if !self.open_origin(b.origin.clone(), window, cx) {
            return;
        }
        match self.tabs.get(self.active).map(|t| &t.view) {
            Some(TabView::File(f)) => {
                f.update(cx, |f, cx| f.goto_line(b.pane, b.line, cx));
                window.focus(&f.focus_handle(cx), cx);
            }
            Some(TabView::Tree(t)) => {
                if let Some(file) = &b.file {
                    let (file, pane, line) = (file.clone(), b.pane, b.line);
                    t.update(cx, |t, cx| t.reveal(file, Some((pane, line)), cx));
                }
            }
            _ => {}
        }
    }

    fn render_title_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let title = self.tabs.get(self.active).map(|t| t.title.clone()).unwrap_or_default();
        TitleBar::new().child(
            h_flex()
                .flex_1()
                .min_w_0()
                .gap_2()
                .pr_2()
                .child(self.menu_bar.clone())
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_sm()
                        .text_center()
                        .text_color(cx.theme().muted_foreground)
                        .child(title),
                )
                .child(
                    Button::new("settings")
                        .icon(IconName::Settings)
                        .ghost()
                        .small()
                        .tooltip("Settings (Ctrl+,)")
                        .on_click(cx.listener(|_, _, window, cx| settings_dialog::open(window, cx))),
                ),
        )
    }

    fn render_tabs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let last = self.tabs.len().saturating_sub(1);
        h_flex()
            .h(gpui::rems(2.1))
            .flex_none()
            .bg(theme.tab_bar)
            .border_b_1()
            .border_color(theme.border)
            .children(self.tabs.iter().enumerate().map(|(i, tab)| {
                let active = i == self.active;
                let drop_color = theme.primary;
                h_flex()
                    .id(("tab", i))
                    .debug_selector(|| format!("tab:{i}"))
                    .h_full()
                    .pl_3()
                    .pr_1()
                    .gap_2()
                    .max_w(px(420.0))
                    .text_sm()
                    .border_r_1()
                    .border_color(theme.border)
                    // The comparison's own tab shows what the navigator selects (a preview).
                    .when(matches!(tab.view, TabView::Tree(_)), |el| el.italic())
                    .when(active, |el| {
                        el.bg(theme.tab_active).text_color(theme.tab_active_foreground).border_b_2().border_color(theme.primary)
                    })
                    .when(!active, |el| el.text_color(theme.tab_foreground).hover(|s| s.bg(theme.list_hover)))
                    .on_click(cx.listener(move |this, _, window, cx| this.activate(i, window, cx)))
                    // Like a browser: middle click closes, drag and drop reorders.
                    .on_mouse_down(
                        MouseButton::Middle,
                        cx.listener(move |this, _: &gpui::MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            this.close(i, window, cx);
                        }),
                    )
                    .on_drag(DraggedTab { ix: i, title: tab.title.clone() }, |d, _, _, cx| cx.new(|_| d.clone()))
                    .drag_over::<DraggedTab>(move |s, _, _, _| s.border_l_2().border_color(drop_color))
                    .on_drop(cx.listener(move |this, d: &DraggedTab, _, cx| this.move_tab(d.ix, i, cx)))
                    // An agent's tab: its session's label, with a dot while it works.
                    .children(self.tab_label(i).map(|label| {
                        let working = tab.owner.as_deref().is_some_and(|o| agent_status::has(o, cx));
                        let owner = tab.owner.as_deref().and_then(|o| self.clients.get(o));
                        let mut tip = match owner.and_then(|c| c.name.clone()) {
                            Some(n) => format!("Opened by {n} ({label})"),
                            None => format!("Opened by an agent ({label})"),
                        };
                        if let Some(s) = tab.owner.as_deref().and_then(|o| self.client_session(o)) {
                            tip.push_str(&format!(", session {s}"));
                        }
                        h_flex()
                            .id(("tab-label", i))
                            .tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(tip.clone()).build(window, cx))
                            .debug_selector(|| format!("tab-label:{i}"))
                            .flex_none()
                            .max_w(px(140.0))
                            .gap_1()
                            .px_1()
                            .rounded_sm()
                            .text_xs()
                            .not_italic()
                            .bg(theme.muted)
                            .text_color(theme.muted_foreground)
                            .when(working, |el| el.child(div().flex_none().size(px(6.0)).rounded_full().bg(theme.primary)))
                            .child(div().truncate().child(label))
                    }))
                    .child(div().truncate().child(tab.title.clone()))
                    .child(
                        Button::new(("close", i))
                            .icon(IconName::Close)
                            .ghost()
                            .xsmall()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.close(i, window, cx);
                            })),
                    )
            }))
            .child(
                Button::new("new-tab")
                    .icon(IconName::Plus)
                    .ghost()
                    .xsmall()
                    .ml_1()
                    .tooltip("New comparison (Ctrl+N)")
                    .on_click(cx.listener(|this, _, window, cx| this.open(Request::Start, None, window, cx))),
            )
            // Dropped behind the last tab: becomes the last.
            .child(
                div()
                    .id("tab-bar-rest")
                    .flex_1()
                    .h_full()
                    .on_drop(cx.listener(move |this, d: &DraggedTab, _, cx| this.move_tab(d.ix, last, cx))),
            )
    }

    /// Ctrl+wheel zooms; it is caught in the capture phase so lists and the diff do not scroll.
    fn zoom_listener(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity().downgrade();
        canvas(
            |_, _, _| (),
            move |bounds, (), window, _| {
                let this = this.clone();
                window.on_mouse_event(move |ev: &ScrollEvent, phase, _, cx| {
                    if phase != DispatchPhase::Capture || !ev.modifiers.control || !bounds.contains(&ev.position) {
                        return;
                    }
                    cx.stop_propagation();
                    let dy = match ev.delta {
                        ScrollDelta::Lines(p) => p.y * 40.0,
                        ScrollDelta::Pixels(p) => f32::from(p.y),
                    };
                    let steps = this
                        .update(cx, |this, _| {
                            this.zoom_acc += dy;
                            let steps = (this.zoom_acc / 40.0).trunc();
                            this.zoom_acc -= steps * 40.0;
                            steps as i32
                        })
                        .unwrap_or(0);
                    if steps != 0 {
                        state::zoom(cx, steps);
                    }
                });
            },
        )
        .absolute()
        .size_full()
    }
}

fn show_about(window: &mut Window, cx: &mut App) {
    window.open_dialog(cx, |dialog, _, cx| {
        let theme = cx.theme();
        dialog.title("About fastdiff").w(px(460.0)).child(
            v_flex()
                .gap_2()
                .child(div().text_lg().font_weight(gpui::FontWeight::SEMIBOLD).child(format!("fastdiff {}", env!("CARGO_PKG_VERSION"))))
                .child("Fast comparison of files, folders and git revisions.")
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(format!("Config: {}", config::config_dir().display())),
                )
                .child(div().text_xs().text_color(theme.muted_foreground).child("MIT OR Apache-2.0 OR GPL-3.0-or-later")),
        )
    });
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        window.set_rem_size(state::rem_size(state::settings(cx)));
        let content = self.tabs.get(self.active).map(|t| t.view.element(cx));
        let focus = review::focus_mode(cx);
        // A tour an agent just started may wait for its comparison to load: say so on the card.
        let tour_loading = self.active_tour().is_some()
            && (self.active_tree().is_some_and(|t| t.read(cx).is_scanning())
                || self.active_file_view(cx).is_none_or(|f| f.read(cx).is_loading()));
        if tour_loading {
            // Check again shortly; loading finishes without telling the workspace.
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(std::time::Duration::from_millis(250)).await;
                let _ = this.update(cx, |_, cx| cx.notify());
            })
            .detach();
        }
        let card_pos = self.tour_card_pos(cx);
        let tour_card = self.active_tour().map(|t| tour::render(t, tour_loading, card_pos, cx.entity().downgrade(), cx));
        let main = v_flex()
            .size_full()
            .relative()
            // One tab needs no tab bar, unless it is an agent's: its label says whose it is.
            .when((self.tabs.len() > 1 || self.tab_label(0).is_some()) && !focus, |el| el.child(self.render_tabs(cx)))
            .when(focus, |el| {
                el.child(
                    h_flex()
                        .px_3()
                        .py_1()
                        .gap_3()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .border_b_1()
                        .border_color(cx.theme().border)
                        .child(div().text_color(cx.theme().foreground).child("Focus mode"))
                        .child("Space confirms the unit and goes to the next unread · ]u / Alt+U next unread · Ctrl+Alt+F leaves")
                        .children(self.active_review(cx).and_then(|r| review_ui::status_text(&r, cx))),
                )
            })
            .children(self.render_agent_status(cx))
            .child(div().flex_1().min_h_0().children(content))
            .child(cards::measure(self.main_size.clone()))
            .when(self.card_grab.is_some(), |el| el.child(cards::release_watch(cx.entity().downgrade())))
            // A card dragged by its header follows the mouse, inside this area.
            .on_drag_move(cx.listener(|this, ev: &gpui::DragMoveEvent<cards::CardDrag>, _, cx| this.drag_card(ev, cx)))
            .children(tour_card);
        // The navigator of a folder or git comparison stays beside all of its tabs.
        let body = match self.active_tree().filter(|_| !focus) {
            Some(tree) => h_resizable("workspace-split")
                .child(resizable_panel().size(px(460.0)).size_range(px(240.0)..px(1400.0)).child(tree))
                .child(resizable_panel().child(main))
                .into_any_element(),
            None => main.into_any_element(),
        };
        v_flex()
            .id("workspace")
            .key_context("Workspace")
            .relative()
            .size_full()
            // No background here: gpui-component's Root already paints it, and painting it
            // twice would make a translucent window opaque.
            .text_color(cx.theme().foreground)
            .font_family(cx.theme().font_family.clone())
            .on_action(cx.listener(|this, _: &NextFile, _, cx| this.step_file(true, cx)))
            .on_action(cx.listener(|this, _: &PrevFile, _, cx| this.step_file(false, cx)))
            .on_action(cx.listener(|this, _: &Refresh, window, cx| this.refresh(window, cx)))
            .on_action(cx.listener(|this, _: &CloseTab, window, cx| this.close(this.active, window, cx)))
            .on_action(cx.listener(|this, _: &NextTab, window, cx| {
                let n = this.tabs.len().max(1);
                this.activate((this.active + 1) % n, window, cx)
            }))
            .on_action(cx.listener(|this, _: &PrevTab, window, cx| {
                let n = this.tabs.len().max(1);
                this.activate((this.active + n - 1) % n, window, cx)
            }))
            .on_action(cx.listener(|this, _: &NewComparison, window, cx| this.open(Request::Start, None, window, cx)))
            .on_action(cx.listener(|this, _: &OpenFiles, window, cx| this.prompt_open(true, true, window, cx)))
            .on_action(cx.listener(|this, _: &OpenFolders, window, cx| this.prompt_open(false, true, window, cx)))
            .on_action(cx.listener(|this, _: &OpenRepository, window, cx| this.prompt_open(false, false, window, cx)))
            .on_action(cx.listener(|this, a: &OpenRecent, window, cx| {
                if let Some(o) = state::recent(cx).get(a.0).cloned() {
                    this.open_origin(o, window, cx);
                }
            }))
            .on_action(cx.listener(|this, a: &OpenBookmark, window, cx| {
                if let Some(b) = state::bookmarks(cx).get(a.0).cloned() {
                    this.goto_bookmark(&b, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &AddBookmark, window, cx| this.add_bookmark(window, cx)))
            .on_action(cx.listener(|_, _: &ManageBookmarks, window, cx| {
                bookmarks::open_manage(cx.entity().downgrade(), window, cx)
            }))
            .on_action(cx.listener(|_, _: &OpenSettings, window, cx| settings_dialog::open(window, cx)))
            .on_action(cx.listener(|_, _: &OpenConfigFolder, _, cx| {
                let dir = config::config_dir();
                let _ = std::fs::create_dir_all(dir.join("themes"));
                cx.open_with_system(&dir);
            }))
            .on_action(cx.listener(|_, _: &ZoomIn, _, cx| state::zoom(cx, 1)))
            .on_action(cx.listener(|_, _: &ZoomOut, _, cx| state::zoom(cx, -1)))
            .on_action(cx.listener(|_, _: &ZoomReset, _, cx| state::zoom(cx, 0)))
            .on_action(cx.listener(|_, _: &ThemeSystem, _, cx| {
                state::update_settings(cx, |s| s.theme_mode = config::ThemeMode::System)
            }))
            .on_action(cx.listener(|_, _: &ThemeLight, _, cx| {
                state::update_settings(cx, |s| s.theme_mode = config::ThemeMode::Light)
            }))
            .on_action(cx.listener(|_, _: &ThemeDark, _, cx| {
                state::update_settings(cx, |s| s.theme_mode = config::ThemeMode::Dark)
            }))
            .on_action(cx.listener(|_, _: &ToggleBlur, _, cx| state::update_settings(cx, |s| s.blur = !s.blur)))
            .on_action(cx.listener(|_, _: &ToggleWrap, _, cx| state::update_settings(cx, |s| s.wrap_lines = !s.wrap_lines)))
            .on_action(cx.listener(|_, _: &ToggleVim, _, cx| state::update_settings(cx, |s| s.vim_mode = !s.vim_mode)))
            .on_action(cx.listener(|this, _: &GotoFile, window, cx| this.goto_file(window, cx)))
            .on_action(cx.listener(|this, _: &FocusNavigation, window, cx| this.focus_navigation(window, cx)))
            .on_action(cx.listener(|this, _: &FindText, window, cx| this.find_text(window, cx)))
            .on_action(cx.listener(|this, a: &SetMark, window, cx| this.set_mark(a.0, window, cx)))
            .on_action(cx.listener(|this, a: &JumpMark, window, cx| this.jump_mark(a.0, window, cx)))
            .on_action(cx.listener(|_, _: &ShowShortcuts, window, cx| shortcuts::open(window, cx)))
            .on_action(cx.listener(|_, _: &CommandPalette, window, cx| palette::open(window, cx)))
            .on_action(cx.listener(|_, _: &ShowTours, window, cx| tour::open_list(cx.entity().downgrade(), window, cx)))
            .on_action(cx.listener(|this, _: &ToggleReviewMode, window, cx| this.toggle_review_mode(window, cx)))
            .on_action(cx.listener(|this, _: &ToggleFocusMode, window, cx| {
                let on = !review::focus_mode(cx);
                review::set_focus_mode(on, cx);
                this.sync_review_menu(cx);
                if on && !this.active_review(cx).is_some_and(|r| r.read(cx).mode()) {
                    window.push_notification("Focus mode works best with review mode on (Ctrl+Shift+R).", cx);
                }
                if let Some(f) = this.active_file_view(cx) {
                    window.focus(&f.focus_handle(cx), cx);
                }
                cx.notify();
            }))
            .on_action(cx.listener(|this, a: &SetReadingOrder, window, cx| {
                if let Some(o) = fastdiff_review::order::Order::ALL.get(a.0) {
                    review::set_reading_order(*o, cx);
                    this.sync_review_menu(cx);
                    let note = if *o == fastdiff_review::order::Order::Chapters {
                        " Chapters come from an agent's reading guide (set_review_guide); without one, the order falls back to dependencies."
                    } else {
                        ""
                    };
                    window.push_notification(format!("Reading order: {}. The Unread buffer follows it.{note}", o.label()), cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleDimRead, _, cx| {
                state::update_settings(cx, |s| s.review_dim_read = !s.review_dim_read);
                this.sync_review_menu(cx);
            }))
            .on_action(cx.listener(|this, _: &CompareWithClipboard, window, cx| this.compare_with_clipboard(window, cx)))
            .on_action(cx.listener(|this, _: &OpenUnreadBuffer, window, cx| this.open_buffer(buffer::Source::Unread, window, cx)))
            .on_action(cx.listener(|this, _: &OpenFlaggedBuffer, window, cx| this.open_buffer(buffer::Source::Flagged, window, cx)))
            .on_action(cx.listener(|this, _: &OpenFindingsBuffer, window, cx| this.open_buffer(buffer::Source::Findings, window, cx)))
            .on_action(cx.listener(|this, _: &OpenSinceBuffer, window, cx| this.open_buffer(buffer::Source::Since, window, cx)))
            .on_action(cx.listener(|this, _: &OpenPinboard, window, cx| this.open_buffer(buffer::Source::Pinboard, window, cx)))
            .on_action(cx.listener(|this, _: &SearchChanges, window, cx| this.search_changes(window, cx)))
            .on_action(cx.listener(|this, _: &OpenCallersBuffer, window, cx| {
                match this.active_file_view(cx).and_then(|f| f.read(cx).word_at_cursor()) {
                    Some(w) => this.open_buffer(buffer::Source::Callers(w), window, cx),
                    None => window.push_notification("Put the cursor on a name first.", cx),
                }
            }))
            .on_action(cx.listener(|this, _: &OpenSymbolBuffer, window, cx| {
                match this.active_file_view(cx).and_then(|f| f.read(cx).word_at_cursor()) {
                    Some(w) => this.open_buffer(buffer::Source::Symbol(w), window, cx),
                    None => window.push_notification("Put the cursor on a name first.", cx),
                }
            }))
            .on_action(cx.listener(|this, _: &ReviewCoverage, window, cx| this.review_action(review_ui::ReviewAction::Coverage, window, cx)))
            .on_action(cx.listener(|this, _: &ReviewHelp, window, cx| this.review_action(review_ui::ReviewAction::Coverage, window, cx)))
            .on_action(cx.listener(|this, _: &FinishRound, window, cx| this.review_action(review_ui::ReviewAction::FinishRound, window, cx)))
            .on_action(cx.listener(|this, _: &MarkRestRead, window, cx| this.review_action(review_ui::ReviewAction::MarkRestRead, window, cx)))
            .on_action(cx.listener(|this, _: &ClearCoverage, window, cx| this.review_action(review_ui::ReviewAction::Clear, window, cx)))
            .on_action(cx.listener(|this, _: &DiscardReview, window, cx| this.review_action(review_ui::ReviewAction::Discard, window, cx)))
            .on_action(cx.listener(|this, _: &SpeedSkim, window, cx| this.review_action(review_ui::ReviewAction::Speed(fastdiff_review::tracker::Speed::Skim), window, cx)))
            .on_action(cx.listener(|this, _: &SpeedNormal, window, cx| this.review_action(review_ui::ReviewAction::Speed(fastdiff_review::tracker::Speed::Normal), window, cx)))
            .on_action(cx.listener(|this, _: &SpeedCareful, window, cx| this.review_action(review_ui::ReviewAction::Speed(fastdiff_review::tracker::Speed::Careful), window, cx)))
            .on_action(cx.listener(|this, _: &NextTourStep, window, cx| this.tour_step(1, window, cx)))
            .on_action(cx.listener(|this, _: &PrevTourStep, window, cx| this.tour_step(-1, window, cx)))
            .on_action(cx.listener(|this, _: &CloseTour, _, cx| {
                // Esc closes the tour only while one runs; otherwise it goes on as before.
                if this.active_tour().is_some() {
                    this.close_tour(cx);
                } else {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &ShowAnnotations, window, cx| {
                let dirs = this.open_dirs(cx);
                annotations::open_list(cx.entity().downgrade(), annotations::active_comparison(this, cx), dirs, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ClearComparisonNotes, window, cx| annotations::confirm_clear(annotations::Clear::All, annotations::active_comparison(this, cx), window, cx)))
            .on_action(cx.listener(|this, _: &ClearResolvedNotes, window, cx| annotations::confirm_clear(annotations::Clear::Resolved, annotations::active_comparison(this, cx), window, cx)))
            .on_action(cx.listener(|this, _: &ClearAgentNotes, window, cx| annotations::confirm_clear(annotations::Clear::Agents, annotations::active_comparison(this, cx), window, cx)))
            .on_action(cx.listener(|this, _: &ResetReviewCounters, window, cx| this.review_action(review_ui::ReviewAction::Reset, window, cx)))
            .on_action(cx.listener(|_, _: &ShowReviews, window, cx| review_ui::open_reviews(window, cx)))
            .on_action(cx.listener(|this, a: &OpenMenu, window, cx| {
                this.menu_bar.update(cx, |m, cx| m.toggle(a.0, window, cx));
            }))
            .on_action(cx.listener(|this, a: &OpenTabAt, window, cx| this.open_tab_at(&a.path, a.pane, a.line, window, cx)))
            .on_action(cx.listener(|this, _: &OpenCommandLine, window, cx| this.open_command_line(window, cx)))
            .on_action(cx.listener(|this, _: &CloseCommandLine, window, cx| this.close_command_line(window, cx)))
            .on_action(cx.listener(|this, _: &CommandHistoryPrev, window, cx| this.command_history_step(true, window, cx)))
            .on_action(cx.listener(|this, _: &CommandHistoryNext, window, cx| this.command_history_step(false, window, cx)))
            // From the file views of the tabs, which are not inside the navigator.
            .on_action(cx.listener(|this, _: &FocusList, window, cx| this.focus_list(window, cx)))
            .on_action(cx.listener(|this, _: &PaneRight, window, cx| this.focus_comparison(window, cx)))
            .on_action(cx.listener(|this, _: &PaneNext, window, cx| this.focus_comparison(window, cx)))
            .on_action(cx.listener(|this, _: &ScrollPreviewDown, _, cx| this.scroll_preview(5.0, cx)))
            .on_action(cx.listener(|this, _: &ScrollPreviewUp, _, cx| this.scroll_preview(-5.0, cx)))
            .on_action(cx.listener(|this, _: &ShowOverview, window, cx| this.show_overview(window, cx)))
            .on_action(cx.listener(|this, a: &ShowOnly, window, cx| this.show_only(a.0, window, cx)))
            .on_action(cx.listener(|this, _: &SaveReviewReport, window, cx| this.save_report_dialog(window, cx)))
            .on_action(cx.listener(|this, _: &CopyReviewReport, window, cx| this.review_report(true, window, cx)))
            .on_action(cx.listener(|this, _: &ShowTrail, window, cx| {
                this.active_tree().inspect(|t| t.update(cx, |t, _| t.trail.dedup()));
                this.show_trail(window, cx)
            }))
            .on_action(cx.listener(|this, a: &RevealDefinition, window, cx| {
                let Some(tree) = this.active_tree() else { return };
                let from = this.active_location(cx);
                let (path, pane, line) = (a.path.clone(), a.pane, a.line);
                tree.update(cx, |t, cx| t.reveal_definition(from, path, pane, line, window, cx));
            }))
            .on_action(cx.listener(|this, _: &JumpBack, window, cx| {
                let (Some(tree), here) = (this.active_tree(), this.active_location(cx)) else { return };
                tree.update(cx, |t, cx| t.jump(false, here, window, cx));
            }))
            .on_action(cx.listener(|this, _: &JumpForward, window, cx| {
                let (Some(tree), here) = (this.active_tree(), this.active_location(cx)) else { return };
                tree.update(cx, |t, cx| t.jump(true, here, window, cx));
            }))
            .on_action(cx.listener(|_, _: &About, window, cx| show_about(window, cx)))
            .child(self.render_title_bar(cx))
            .child(div().flex_1().min_h_0().child(body))
            .children(self.render_command_line(cx))
            .child(self.zoom_listener(cx))
    }
}

/// Set up the app globals for a UI test: settings from an empty config directory (shared by
/// all tests of the process), changed by `settings`.
#[cfg(test)]
pub(crate) fn test_app(cx: &mut gpui::TestAppContext, settings: impl FnOnce(&mut config::Settings)) {
    static CONFIG: std::sync::Once = std::sync::Once::new();
    CONFIG.call_once(|| {
        // Each test process has its own config dir, which outlives it (statics are not dropped):
        // remove those of earlier runs, left for an hour so parallel runs keep theirs.
        if let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) {
            for e in entries.flatten() {
                let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age.as_secs() > 3600);
                if old && e.file_name().to_string_lossy().starts_with("fastdiff-test-config-") {
                    let _ = std::fs::remove_dir_all(e.path());
                }
            }
        }
        let dir = std::env::temp_dir().join(format!("fastdiff-test-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // SAFETY: set once, before any test reads it.
        unsafe {
            std::env::set_var("FASTDIFF_CONFIG_DIR", &dir);
            std::env::set_var("FASTDIFF_DATA_DIR", &dir);
            std::env::set_var("FASTDIFF_MCP_ENDPOINT", dir.join("mcp.sock"));
        }
    });
    cx.update(|cx| {
        gpui_component::init(cx);
        state::init(cx);
        actions::bind(cx);
        menus::install(cx);
        annotations::init(cx);
        review::init(cx);
        // Tests call the tools in process. With the socket on, every test app of the process
        // would race for the one endpoint, and its server threads would wake other tests' apps.
        gpui::BorrowAppContext::update_global::<state::AppState, _>(cx, |s, _| s.settings.mcp_stdio = false);
        crate::mcp::init(cx);
        gpui::BorrowAppContext::update_global::<state::AppState, _>(cx, |s, _| settings(&mut s.settings));
    });
}

#[cfg(test)]
mod ui_tests {
    use super::*;
    use crate::input::TreeSpec;
    use gpui::{TestAppContext, VisualTestContext};
    use crate::test_util::TestDir;
    use std::sync::Arc;

    /// A workspace with a folder comparison of `files` (path, left text, right text).
    fn tree_workspace<'a>(
        cx: &'a mut TestAppContext,
        name: &str,
        files: &[(&str, &str, &str)],
        vim: bool,
    ) -> (Entity<Workspace>, &'a mut VisualTestContext, TestDir) {
        tree_workspace_from(cx, name, files, vim, false)
    }

    /// `with_origin`: the comparison knows its folders, as one opened from the command line.
    fn tree_workspace_from<'a>(
        cx: &'a mut TestAppContext,
        name: &str,
        files: &[(&str, &str, &str)],
        vim: bool,
        with_origin: bool,
    ) -> (Entity<Workspace>, &'a mut VisualTestContext, TestDir) {
        let dir = TestDir::new(&format!("fastdiff-ws-test-{name}-"));
        for (path, a, b) in files {
            for (side, text) in [("a", a), ("b", b)] {
                let p = dir.join(side).join(path);
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(p, text).unwrap();
            }
        }
        test_app(cx, |s| s.vim_mode = vim);
        let spec = TreeSpec {
            sources: vec![
                Arc::new(fastdiff_tree::FsSource::new(dir.join("a"))),
                Arc::new(fastdiff_tree::FsSource::new(dir.join("b"))),
            ],
            repo: None,
            title: "test".into(),
        };
        // Inside a Root, as in the app, for dialogs and notifications.
        let slot = std::rc::Rc::new(std::cell::RefCell::new(None));
        let s2 = slot.clone();
        let origin = with_origin.then(|| Origin { paths: vec![dir.join("a").display().to_string(), dir.join("b").display().to_string()], repo: None, cached: false });
        let (_, cx) = cx.add_window_view(move |window, cx| {
            let ws = cx.new(|cx| Workspace::new(Request::Trees(spec), origin, Args::default(), window, cx));
            *s2.borrow_mut() = Some(ws.clone());
            crate::mcp::register_workspace(window.window_handle(), ws.downgrade(), None, cx);
            Root::new(ws, window, cx)
        });
        let ws: Entity<Workspace> = slot.borrow_mut().take().unwrap();
        scanned(&ws, cx);
        (ws, cx, dir)
    }

    /// Let the scan of the active tab's comparison finish, and its view catch up.
    fn scanned(ws: &Entity<Workspace>, cx: &mut VisualTestContext) {
        let tree = cx.update(|_, cx| ws.read(cx).active_tree().unwrap());
        cx.update(|_, cx| tree.update(cx, |t, _| t.wait_for_scan()));
        // The scan ran on threads of its own. What follows it (select the first change or the
        // file to reveal, draw again) is up to the view's poll, which runs on a timer that only
        // the test clock moves: without this the tests go on with a stale frame and nothing
        // selected.
        cx.executor().advance_clock(std::time::Duration::from_millis(100));
        cx.run_until_parked();
    }

    /// (tab titles, active tab, whether the navigator has the focus)
    fn state(ws: &Entity<Workspace>, cx: &mut VisualTestContext) -> (Vec<String>, usize, bool) {
        cx.run_until_parked();
        cx.update(|window, cx| {
            let w = ws.read(cx);
            let nav = w.active_tree().is_some_and(|t| t.focus_handle(cx).contains_focused(window, cx));
            (w.tabs.iter().map(|t| t.title.to_string()).collect(), w.active, nav)
        })
    }

    #[gpui::test]
    fn navigator_beside_kept_tabs(cx: &mut TestAppContext) {
        let files = [("x.txt", "1\n", "2\n"), ("y.txt", "1\n", "3\n")];
        let (ws, cx, _dir) = tree_workspace(cx, "tabs", &files, false);
        assert_eq!(state(&ws, cx), (vec!["test".into()], 0, true), "the first change is previewed");
        // Ctrl+Enter keeps the file in a tab of its own and switches to it; the navigator goes on.
        cx.simulate_keystrokes("ctrl-enter");
        assert_eq!(state(&ws, cx), (vec!["test".into(), "x.txt".into()], 1, true));
        assert!(cx.debug_bounds("tree-row:y.txt").is_some(), "the navigator stays beside the kept tab");
        cx.simulate_keystrokes("ctrl-enter");
        assert_eq!(state(&ws, cx).0.len(), 2, "keeping it again switches to the open tab");
        // Moving in the navigator shows the comparison's own tab again.
        cx.simulate_keystrokes("down");
        assert_eq!(state(&ws, cx), (vec!["test".into(), "x.txt".into()], 0, true));
        // Middle click on y.txt: another kept tab, next to the active one.
        let row = cx.debug_bounds("tree-row:y.txt").unwrap().center();
        cx.simulate_mouse_down(row, MouseButton::Middle, gpui::Modifiers::default());
        assert_eq!(state(&ws, cx), (vec!["test".into(), "y.txt".into(), "x.txt".into()], 1, true));
        // Drag and drop: the comparison's tab to the end.
        cx.update(|_, cx| ws.update(cx, |w, cx| w.move_tab(0, 2, cx)));
        assert_eq!(state(&ws, cx).0, vec!["y.txt".to_string(), "x.txt".into(), "test".into()]);
        assert_eq!(state(&ws, cx).1, 0, "the active tab moves along");
        // Middle click on a tab closes it.
        let tab = cx.debug_bounds("tab:1").unwrap().center();
        cx.simulate_mouse_down(tab, MouseButton::Middle, gpui::Modifiers::default());
        assert_eq!(state(&ws, cx).0, vec!["y.txt".to_string(), "test".into()]);
        // A middle click on the comparison's own tab closes only that tab.
        let tab = cx.debug_bounds("tab:1").unwrap().center();
        cx.simulate_mouse_down(tab, MouseButton::Middle, gpui::Modifiers::default());
        assert_eq!(state(&ws, cx).0, vec!["y.txt".to_string()]);
        // Moving in the navigator brings it back, in front of the kept file.
        cx.simulate_keystrokes("up");
        assert_eq!(state(&ws, cx), (vec!["test".into(), "y.txt".into()], 0, true));
        // The last tab leaves a new comparison, not a closed window.
        cx.update(|window, cx| ws.update(cx, |w, cx| w.close(1, window, cx)));
        cx.update(|window, cx| ws.update(cx, |w, cx| w.close(0, window, cx)));
        assert_eq!(state(&ws, cx).0, vec!["New comparison".to_string()]);
    }

    /// A full middle click (down and up) on tab `ix`.
    fn middle_click_tab(ws: &Entity<Workspace>, cx: &mut VisualTestContext, ix: usize) {
        let n = cx.update(|_, cx| ws.read(cx).tabs.len());
        assert!(ix < n, "tab {ix} of {n}");
        // debug_bounds takes a &'static str; a few leaked bytes per click in a test.
        let selector: &'static str = Box::leak(format!("tab:{ix}").into_boxed_str());
        let tab = cx.debug_bounds(selector).unwrap().center();
        cx.simulate_mouse_down(tab, MouseButton::Middle, gpui::Modifiers::default());
        cx.simulate_mouse_up(tab, MouseButton::Middle, gpui::Modifiers::default());
    }

    #[gpui::test]
    fn middle_click_closes_only_that_tab(cx: &mut TestAppContext) {
        let files = [("x.txt", "1\n", "2\n"), ("y.txt", "1\n", "3\n"), ("z.txt", "1\n", "4\n")];
        let (ws, cx, _dir) = tree_workspace(cx, "middle-click", &files, false);
        // Keep x.txt and y.txt in tabs of their own, then the overview in the comparison's tab.
        cx.simulate_keystrokes("ctrl-enter");
        cx.simulate_keystrokes("down");
        let row = cx.debug_bounds("tree-row:y.txt").unwrap().center();
        cx.simulate_mouse_down(row, MouseButton::Middle, gpui::Modifiers::default());
        cx.simulate_mouse_up(row, MouseButton::Middle, gpui::Modifiers::default());
        cx.update(|window, cx| ws.update(cx, |w, cx| w.select_tab(0, window, cx)));
        cx.update(|window, cx| ws.update(cx, |w, cx| w.show_overview(window, cx)));
        cx.update(|_, cx| ws.update(cx, |w, cx| w.move_tab(0, 1, cx)));
        cx.run_until_parked();
        let (tabs, active, _) = state(&ws, cx);
        assert_eq!(tabs, vec!["y.txt".to_string(), "test".into(), "x.txt".into()]);
        assert_eq!(active, 1);
        assert!(cx.update(|_, cx| ws.read(cx).tabs[1].tree.as_ref().unwrap().read(cx).overview().is_some()));
        // The overview's tab, the active one: the files kept from the comparison stay.
        middle_click_tab(&ws, cx, 1);
        assert_eq!(state(&ws, cx).0, vec!["y.txt".to_string(), "x.txt".into()]);
        middle_click_tab(&ws, cx, 0);
        assert_eq!(state(&ws, cx).0, vec!["x.txt".to_string()]);
    }

    #[gpui::test]
    fn scroll_the_preview_from_the_navigator(cx: &mut TestAppContext) {
        let long: String = (0..200).map(|i| format!("line {i}\n")).collect();
        let files = [("x.txt", long.as_str(), "other\n")];
        let (ws, cx, _dir) = tree_workspace(cx, "scroll", &files, true);
        let top = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|_, cx| ws.read(cx).active_file_view(cx).unwrap().read(cx).scroll_top())
        };
        let before = top(cx);
        cx.simulate_keystrokes("shift-j shift-j");
        assert_eq!(top(cx), before + 10.0);
        cx.simulate_keystrokes("ctrl-up");
        assert_eq!(top(cx), before + 5.0);
        assert!(state(&ws, cx).2, "the navigator keeps the focus");
    }

    #[gpui::test]
    fn vim_ctrl_w_moves_between_list_and_comparison(cx: &mut TestAppContext) {
        let files = [("f.txt", "one\n", "two\n")];
        let (ws, cx, _dir) = tree_workspace(cx, "ctrlw", &files, true);
        let focused = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, cx| {
                let w = ws.read(cx);
                let nav = w.active_tree().unwrap().focus_handle(cx).contains_focused(window, cx);
                let file = w.active_file_view(cx).is_some_and(|f| f.focus_handle(cx).is_focused(window));
                (nav, file)
            })
        };
        assert_eq!(focused(cx), (true, false));
        cx.simulate_keystrokes("ctrl-w l");
        assert_eq!(focused(cx), (false, true), "Ctrl+W l: into the comparison");
        cx.simulate_keystrokes("ctrl-w l");
        assert_eq!(focused(cx), (false, true), "Ctrl+W l in the last pane stays");
        cx.simulate_keystrokes("ctrl-w h");
        assert_eq!(focused(cx), (false, true), "Ctrl+W h: to the left pane first");
        cx.simulate_keystrokes("ctrl-w h");
        assert_eq!(focused(cx), (true, false), "Ctrl+W h in the left pane: back to the list");
        cx.simulate_keystrokes("alt-1");
        assert_eq!(focused(cx), (false, true), "Alt+1 to the comparison");
        cx.simulate_keystrokes("alt-1");
        assert_eq!(focused(cx), (true, false), "and back");
    }

    #[gpui::test]
    fn goto_definition_in_another_file(cx: &mut TestAppContext) {
        let files = [
            ("src/main.rs", "fn main() {\n    parse_args(1);\n}\n", "fn main() {\n    parse_args(2);\n}\n"),
            ("src/args.rs", "\npub fn parse_args(n: u32) {}\n", "\npub fn parse_args(n: u32) {}\n"),
        ];
        let (ws, cx, _dir) = tree_workspace(cx, "gd", &files, true);
        let open_file = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|_, cx| ws.read(cx).active_location(cx))
        };
        // The changed main.rs is previewed; into the comparison, on the call (line 2), gd.
        cx.simulate_keystrokes("ctrl-w l");
        assert_eq!(open_file(cx).map(|l| l.0), Some("src/main.rs".into()));
        // Alt+F12 peeks: a window with the definition, the view stays.
        cx.simulate_keystrokes("^ alt-f12");
        assert!(dialog_open(cx), "the peek opens");
        assert_eq!(open_file(cx).map(|l| l.0), Some("src/main.rs".into()), "the view stays");
        cx.simulate_keystrokes("escape");
        assert!(!dialog_open(cx));
        cx.simulate_keystrokes("^ g d");
        assert_eq!(open_file(cx), Some(("src/args.rs".into(), Some((1, 1)))), "the definition's line");
        cx.simulate_keystrokes("ctrl-o");
        assert_eq!(open_file(cx), Some(("src/main.rs".into(), Some((1, 1)))), "Ctrl+O goes back to the file");
        // From a kept tab: the definition opens in the comparison's own tab, back returns to it.
        cx.simulate_keystrokes("ctrl-w h ctrl-w h ctrl-enter ctrl-w l");
        assert_eq!(state(&ws, cx).1, 1);
        cx.simulate_keystrokes("g g j ^ g d");
        assert_eq!(state(&ws, cx).1, 0, "the comparison's tab shows the definition");
        assert_eq!(open_file(cx).map(|l| l.0), Some("src/args.rs".into()));
    }

    fn dialog_open(cx: &mut VisualTestContext) -> bool {
        cx.run_until_parked();
        cx.update(|window, cx| window.has_active_dialog(cx))
    }

    #[gpui::test]
    fn review_mode_tracks_and_clears_coverage(cx: &mut TestAppContext) {
        let files = [
            ("x.rs", "fn a() {\n    1\n}\n", "fn a() {\n    2\n    3\n}\n"),
            ("y.rs", "fn b() {}\n", "fn b() { 4 }\n"),
        ];
        let (ws, cx, dir) = tree_workspace(cx, "review", &files, false);
        let review = cx.update(|_, cx| ws.read(cx).active_review(cx).unwrap());
        // On; the first time the explanation opens with it.
        cx.dispatch_action(ToggleReviewMode);
        cx.run_until_parked();
        assert!(cx.update(|_, cx| review.read(cx).mode()));
        assert!(cx.update(|window, cx| window.has_active_dialog(cx)), "the explanation opens the first time");
        cx.simulate_keystrokes("escape");
        cx.executor().advance_clock(std::time::Duration::from_secs(1));
        cx.run_until_parked();
        let (total, analyzed) = cx.update(|_, cx| (review.update(cx, |r, _| r.total()), review.read(cx).analysis.is_some()));
        assert!(analyzed, "the comparison is analyzed");
        assert_eq!((total.read, total.percent()), (0.0, Some(0)));
        // The same comparison opened again with its review on: the new list must not be read
        // while it is being built (this panicked).
        let again = cx.update(|window, cx| {
            let spec = TreeSpec {
                sources: vec![Arc::new(fastdiff_tree::FsSource::new(dir.join("a"))), Arc::new(fastdiff_tree::FsSource::new(dir.join("b")))],
                repo: None,
                title: "test".into(),
            };
            cx.new(|cx| tree_view::TreeView::new(spec, None, false, Default::default(), window, cx))
        });
        cx.run_until_parked();
        assert!(cx.update(|_, cx| again.read(cx).review.read(cx).mode()), "the second view shares the review");
        drop(again);
        // The previewed file is read while it is on screen and the user is active.
        let fv = cx.update(|_, cx| ws.read(cx).active_file_view(cx).unwrap());
        cx.run_until_parked();
        for _ in 0..40 {
            cx.update(|_, cx| {
                review::input(cx);
                fv.update(cx, |f, cx| f.review_tick(0.5, true, cx));
            });
        }
        let share = cx.update(|_, cx| review.update(cx, |r, _| r.share("x.rs", false).unwrap()));
        assert_eq!(share.percent(), Some(100), "x.rs is read: {share:?}");
        let total = cx.update(|_, cx| review.update(cx, |r, _| r.total()));
        assert!(total.percent().unwrap() < 100, "y.rs is not: {total:?}");
        // Not while the window is in the background.
        cx.update(|_, cx| review.update(cx, |r, cx| r.clear_coverage(cx)));
        for _ in 0..10 {
            cx.update(|_, cx| fv.update(cx, |f, cx| f.review_tick(0.5, false, cx)));
        }
        let share = cx.update(|_, cx| review.update(cx, |r, _| r.share("x.rs", false).unwrap()));
        assert_eq!(share.read, 0.0, "cleared, and nothing counted while inattentive");
        // x confirms the unit at the cursor; ? flags a line.
        cx.update(|window, cx| {
            let fh = fv.read(cx).focus_handle(cx);
            window.focus(&fh, cx);
        });
        cx.simulate_keystrokes("ctrl-home down x ?");
        cx.run_until_parked();
        let (confirmed, flags) = cx.update(|_, cx| (review.read(cx).confirmed.len(), review.read(cx).flags.len()));
        assert_eq!((confirmed, flags), (1, 1));
        // Clear coverage asks first; confirmations go, flags stay.
        cx.dispatch_action(ClearCoverage);
        cx.run_until_parked();
        assert!(cx.update(|window, cx| window.has_active_dialog(cx)));
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let (confirmed, flags) = cx.update(|_, cx| (review.read(cx).confirmed.len(), review.read(cx).flags.len()));
        assert_eq!((confirmed, flags), (0, 1));
        // Reset Review Counters asks, then the flags and the agents' reading go too.
        let session = cx.update(|_, cx| review.read(cx).session.as_ref().unwrap().id);
        let store = cx.update(|_, cx| annotations::store(cx).unwrap());
        store.mark_review_read(session, "claude (s-1a2b3c)", &[(1, 1.0)]).unwrap();
        cx.update(|window, cx| {
            let fh = fv.read(cx).focus_handle(cx);
            window.focus(&fh, cx);
        });
        cx.dispatch_action(ResetReviewCounters);
        cx.run_until_parked();
        assert!(cx.update(|window, cx| window.has_active_dialog(cx)));
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(cx.update(|_, cx| review.read(cx).flags.len()), 0);
        assert!(store.review_readers(session).unwrap().is_empty());
    }

    #[gpui::test]
    fn buffers_stack_excerpts_and_open_their_files(cx: &mut TestAppContext) {
        let files = [
            ("a.rs", "fn one() {\n    old_a();\n}\n", "fn one() {\n    new_a();\n}\n"),
            ("b.rs", "fn two() {\n    old_b();\n}\n", "fn two() {\n    new_b();\n    one();\n}\n"),
            ("c.rs", "fn three() {\n    one();\n}\n", "fn three() {\n    one();\n}\n"),
        ];
        let (ws, cx, _dir) = tree_workspace_from(cx, "buffers", &files, false, true);
        let settle = |cx: &mut VisualTestContext| {
            for _ in 0..10 {
                cx.executor().advance_clock(std::time::Duration::from_millis(300));
                cx.run_until_parked();
            }
        };
        cx.dispatch_action(OpenUnreadBuffer);
        settle(cx);
        let (titles, text) = cx.update(|_, cx| {
            let w = ws.read(cx);
            let f = w.active_file_view(cx).unwrap();
            let b = f.read(cx).buffer().map(|b| b.built.new.clone()).unwrap_or_default();
            (w.tabs.iter().map(|t| t.title.to_string()).collect::<Vec<_>>(), b)
        });
        assert!(titles.contains(&"Unread".to_string()), "{titles:?}");
        assert!(text.contains("── a.rs › one") && text.contains("── b.rs › two"), "{text}");
        assert!(text.contains("new_a();") && text.contains("new_b();"));
        // Enter on a line of b.rs opens b.rs at that line.
        let fv = cx.update(|_, cx| ws.read(cx).active_file_view(cx).unwrap());
        cx.update(|window, cx| {
            let fh = fv.read(cx).focus_handle(cx);
            window.focus(&fh, cx);
        });
        // Side by side, so rows are the lines of the new text.
        cx.dispatch_action(ToggleInline);
        cx.run_until_parked();
        let row = text.lines().position(|l| l.contains("new_b")).unwrap();
        cx.simulate_keystrokes("ctrl-home");
        for _ in 0..row {
            cx.simulate_keystrokes("down");
        }
        cx.simulate_keystrokes("p");
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        settle(cx);
        let here = cx.update(|_, cx| ws.read(cx).active_location(cx));
        assert!(format!("{here:?}").contains("b.rs"), "{here:?}");
        // The pinned unit is on the pinboard; a symbol buffer finds definition and use.
        cx.dispatch_action(OpenPinboard);
        settle(cx);
        let text = cx.update(|_, cx| ws.read(cx).active_file_view(cx).unwrap().read(cx).buffer().map(|b| b.built.new.clone()).unwrap_or_default());
        assert!(text.contains("b.rs › two") && !text.contains("a.rs"), "{text}");
        cx.update(|window, cx| ws.update(cx, |w, cx| w.open_buffer(buffer::Source::Symbol("one".into()), window, cx)));
        settle(cx);
        let text = cx.update(|_, cx| ws.read(cx).active_file_view(cx).unwrap().read(cx).buffer().map(|b| b.built.new.clone()).unwrap_or_default());
        let (d, u) = (text.find("defines one"), text.find("uses one"));
        assert!(d.is_some() && u.is_some() && d < u, "{text}");
        // Callers: the unchanged c.rs uses one() too.
        cx.update(|window, cx| ws.update(cx, |w, cx| w.open_buffer(buffer::Source::Callers("one".into()), window, cx)));
        settle(cx);
        let text = cx.update(|_, cx| ws.read(cx).active_file_view(cx).unwrap().read(cx).buffer().map(|b| b.built.new.clone()).unwrap_or_default());
        assert!(text.contains("c.rs › three") && text.contains("not in the change") && text.contains("uses one"), "{text}");
        // Copy Report puts the Markdown report on the clipboard.
        cx.dispatch_action(CopyReviewReport);
        settle(cx);
        let md = cx.update(|_, cx| cx.read_from_clipboard().and_then(|c| c.text())).unwrap_or_default();
        assert!(md.starts_with('#') && md.contains("a.rs") && md.contains("b.rs"), "{md}");
        // Review › Show › Unread Only limits the file list; the same entry again shows all.
        let only = |cx: &mut VisualTestContext| cx.update(|_, cx| ws.read(cx).active_tree().unwrap().read(cx).only_why().map(str::to_string));
        cx.dispatch_action(ShowOnly(0));
        settle(cx);
        assert_eq!(only(cx).as_deref(), Some("(all their lines are read)"));
        cx.dispatch_action(ShowOnly(0));
        settle(cx);
        assert_eq!(only(cx), None);
    }

    #[gpui::test]
    fn escape_closes_dialogs(cx: &mut TestAppContext) {
        let files = [("x.txt", "one\n", "two\n")];
        let (_ws, cx, _dir) = tree_workspace(cx, "esc", &files, false);
        for keys in ["ctrl-p", "f1"] {
            cx.simulate_keystrokes(keys);
            assert!(dialog_open(cx), "{keys} opens a dialog");
            cx.simulate_keystrokes("escape");
            assert!(!dialog_open(cx), "escape closes the {keys} dialog");
            assert!(state(&_ws, cx).2, "the focus is back in the file list after {keys}");
        }
        // Find: from the comparison.
        cx.simulate_keystrokes("alt-1 ctrl-f");
        assert!(dialog_open(cx), "Ctrl+F in the comparison opens Find");
        cx.simulate_input("two");
        cx.simulate_keystrokes("escape");
        assert!(!dialog_open(cx), "escape closes Find");
    }

    #[gpui::test]
    fn menu_mnemonics(cx: &mut TestAppContext) {
        let files = [("x.txt", "one\n", "two\n")];
        let (ws, cx, _dir) = tree_workspace(cx, "menu", &files, false);
        let open = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|_, cx| ws.read(cx).menu_bar.read(cx).open_menu())
        };
        cx.simulate_keystrokes("alt-f");
        assert_eq!(open(cx), Some(0), "Alt+F opens File");
        cx.simulate_keystrokes("right");
        assert_eq!(open(cx), Some(1), "→ the next menu");
        cx.simulate_keystrokes("escape");
        assert_eq!(open(cx), None);
        assert!(state(&ws, cx).2, "the focus is back in the file list");
        // File, Edit, View, Review, Bookmarks, Help.
        for (keys, ix, name) in [("alt-r", 3, "Review"), ("alt-b", 4, "Bookmarks"), ("alt-h", 5, "Help")] {
            cx.simulate_keystrokes("escape");
            cx.simulate_keystrokes(keys);
            assert_eq!(open(cx), Some(ix), "{keys} opens {name}");
        }
    }

    #[gpui::test]
    fn vim_command_line_and_ctrl_w(cx: &mut TestAppContext) {
        let long: String = (1..=50).map(|i| format!("line {i}\n")).collect();
        let files = [("x.txt", long.as_str(), "changed\n"), ("y.txt", "1\n", "2\n")];
        let (ws, cx, _dir) = tree_workspace(cx, "cmd", &files, true);
        cx.simulate_keystrokes("ctrl-enter");
        assert_eq!(state(&ws, cx).0.len(), 2);
        // A lone Ctrl+W (vim's window prefix) does not close the tab.
        cx.simulate_keystrokes("ctrl-w");
        cx.executor().advance_clock(std::time::Duration::from_secs(2));
        assert_eq!(state(&ws, cx).0.len(), 2, "Ctrl+W alone keeps the tab");
        // :42 goes to line 42 of the left file.
        cx.simulate_keystrokes("ctrl-w l ctrl-w h");
        cx.simulate_keystrokes(":");
        assert!(cx.update(|_, cx| ws.read(cx).command_line.is_some()), ": opens the command line");
        cx.simulate_input("42");
        cx.simulate_keystrokes("enter");
        let loc = cx.update(|_, cx| ws.read(cx).active_file_view(cx).unwrap().read(cx).cursor_location());
        assert_eq!(loc.map(|l| (l.0, l.1)), Some((0, 41)));
        // :w does nothing, :frob says so, :q closes the tab.
        cx.simulate_keystrokes(":");
        cx.simulate_input("w");
        cx.simulate_keystrokes("enter");
        assert_eq!(state(&ws, cx).0.len(), 2);
        cx.simulate_keystrokes(": escape");
        assert!(cx.update(|_, cx| ws.read(cx).command_line.is_none()), "escape closes it");
        cx.simulate_keystrokes(":");
        cx.simulate_input("q");
        cx.simulate_keystrokes("enter");
        assert_eq!(state(&ws, cx).0, vec!["test".to_string()], ":q closes the kept tab");
    }

    #[gpui::test]
    fn goto_definition_in_a_new_tab(cx: &mut TestAppContext) {
        let files = [
            ("src/main.rs", "fn main() {\n    parse_args(1);\n}\n", "fn main() {\n    parse_args(2);\n}\n"),
            ("src/args.rs", "\npub fn parse_args(n: u32) {}\n", "\npub fn parse_args(n: u32) {}\n"),
        ];
        let (ws, cx, _dir) = tree_workspace(cx, "gD", &files, true);
        cx.simulate_keystrokes("ctrl-w l ^ g D");
        let (titles, active, _) = state(&ws, cx);
        assert_eq!(titles, vec!["test".to_string(), "args.rs".into()]);
        assert_eq!(active, 1);
        let loc = cx.update(|_, cx| ws.read(cx).active_location(cx));
        assert_eq!(loc, Some(("src/args.rs".into(), Some((1, 1)))));
    }

    fn file_view(ws: &Entity<Workspace>, cx: &mut VisualTestContext) -> Entity<FileDiffView> {
        cx.run_until_parked();
        cx.update(|_, cx| ws.read(cx).active_file_view(cx).unwrap())
    }

    #[gpui::test]
    fn annotations_on_lines_and_in_the_list(cx: &mut TestAppContext) {
        let files = [("x.rs", "a\nb\nc\nd\n", "a\nB\nc\nd\n"), ("y.rs", "1\n", "2\n")];
        // With an origin, so the comparison is this test's own: the test clears all its notes.
        let (ws, cx, dir) = tree_workspace_from(cx, "notes", &files, true, true);
        let x = fastdiff_annotations::normalize_path(&dir.join("b/x.rs")).unwrap();
        let store = cx.update(|_, cx| annotations::store(cx).unwrap());
        let _ = store.delete_where(&fastdiff_annotations::Filter { under: Some(dir.to_path_buf()), include_resolved: true, ..Default::default() });
        // Notes belong to the comparison they were made in.
        let here = cx.update(|_, cx| {
            let (key, label) = annotations::active_comparison(ws.read(cx), cx).unwrap();
            store.comparison(&key, &label).unwrap().id
        });
        let elsewhere = store.comparison(&fastdiff_annotations::ComparisonKey::View("elsewhere".into()), "elsewhere").unwrap().id;
        let note = |line: u32, body: &str| fastdiff_annotations::NewAnnotation {
            comparison: here.clone(),
            path: x.clone(),
            side: None,
            line,
            end_line: None,
            anchor: ["a", "B", "c", "d"][line as usize - 1].into(),
            body: body.into(),
            kind: fastdiff_annotations::Kind::Explanation,
            author: "test".into(),
            topic: Some("t".into()),
            step: None,
        };
        store.add(note(2, "Upper case now. Because.")).unwrap();
        store.add(note(4, "The end.")).unwrap();
        store.add(fastdiff_annotations::NewAnnotation { comparison: elsewhere.clone(), ..note(3, "In another comparison.") }).unwrap();
        cx.update(|_, cx| annotations::changed(cx));
        let f = file_view(&ws, cx);
        let marks = cx.update(|_, cx| f.read(cx).note_lines());
        assert_eq!(marks, vec![(1, 1), (1, 3)], "on the right side, 0-based");
        // The navigator shows a badge on x.rs.
        let counts = cx.update(|_, cx| ws.read(cx).active_tree().unwrap().read(cx).note_count("x.rs"));
        assert_eq!(counts, Some(2));
        // Alt+N goes from note to note and wraps around (the cursor starts on the change).
        let at = |cx: &mut VisualTestContext| cx.update(|_, cx| f.read(cx).cursor_location().map(|c| (c.0, c.1)));
        cx.simulate_keystrokes("ctrl-w l");
        assert_eq!(at(cx), Some((1, 1)));
        cx.simulate_keystrokes("alt-n");
        assert_eq!(at(cx), Some((1, 3)));
        cx.simulate_keystrokes("alt-n");
        assert_eq!(at(cx), Some((1, 1)));
        cx.simulate_keystrokes("alt-shift-n");
        assert_eq!(at(cx), Some((1, 3)));
        // The list: Enter shows the note's line.
        cx.simulate_keystrokes("ctrl-shift-a");
        cx.run_until_parked();
        assert!(cx.update(|window, cx| window.has_active_dialog(cx)));
        cx.simulate_input("upper");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
        let f = file_view(&ws, cx);
        assert_eq!(cx.update(|_, cx| f.read(cx).cursor_location().map(|c| (c.0, c.1))), Some((1, 1)));
        assert!(cx.update(|window, cx| f.focus_handle(cx).is_focused(window)), "the comparison has the focus");
        // Review › Clear Notes of This Comparison… asks, then leaves other comparisons alone.
        cx.dispatch_action(ClearComparisonNotes);
        cx.run_until_parked();
        assert!(cx.update(|window, cx| window.has_active_dialog(cx)), "it asks first");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
        assert!(cx.update(|_, cx| f.read(cx).note_lines()).is_empty());
        let left = store.list(&fastdiff_annotations::Filter { under: Some(dir.to_path_buf()), include_resolved: true, ..Default::default() }).unwrap();
        assert_eq!(left.iter().map(|a| a.comparison.as_str()).collect::<Vec<_>>(), [elsewhere.as_str()]);
        let _ = store.delete_where(&fastdiff_annotations::Filter { under: Some(dir.to_path_buf()), include_resolved: true, ..Default::default() });
    }

    /// A file tab outside a file list works out its comparison in the background and then shows
    /// that comparison's notes only.
    #[gpui::test]
    fn a_file_tab_shows_the_notes_of_its_comparison(cx: &mut TestAppContext) {
        let dir = TestDir::new("fastdiff-ws-test-file-tab-");
        let (a, b) = (dir.join("a.rs"), dir.join("b.rs"));
        std::fs::write(&a, "1\n2\n").unwrap();
        std::fs::write(&b, "1\nTwo\n").unwrap();
        test_app(cx, |_| {});
        let origin = Origin { paths: vec![a.display().to_string(), b.display().to_string()], repo: None, cached: false };
        let store = cx.update(|cx| annotations::store(cx).unwrap());
        let (key, label) = review::comparison_key(Some(&origin), "");
        let here = store.comparison(&key, &label).unwrap().id;
        let elsewhere = store.comparison(&fastdiff_annotations::ComparisonKey::View("elsewhere".into()), "elsewhere").unwrap().id;
        let note = |comparison: &str, line: u32| fastdiff_annotations::NewAnnotation {
            comparison: comparison.into(),
            path: fastdiff_annotations::normalize_path(&b).unwrap(),
            line,
            body: "x".into(),
            author: "test".into(),
            ..Default::default()
        };
        store.add(note(&here, 2)).unwrap();
        store.add(note(&elsewhere, 1)).unwrap();
        let slot = std::rc::Rc::new(std::cell::RefCell::new(None));
        let s2 = slot.clone();
        let files = vec![FileSpec::Path(a.clone()), FileSpec::Path(b.clone())];
        let (_, cx) = cx.add_window_view(move |window, cx| {
            let ws = cx.new(|cx| Workspace::new(Request::Files { files, labels: Vec::new() }, Some(origin), Args::default(), window, cx));
            *s2.borrow_mut() = Some(ws.clone());
            Root::new(ws, window, cx)
        });
        let ws: Entity<Workspace> = slot.borrow_mut().take().unwrap();
        cx.run_until_parked();
        let f = file_view(&ws, cx);
        cx.update(|_, cx| f.update(cx, |_, cx| cx.notify()));
        cx.run_until_parked();
        assert_eq!(cx.update(|_, cx| f.read(cx).comparison(cx).0), key, "the same key as from the command line");
        assert_eq!(cx.update(|_, cx| f.read(cx).note_lines()), vec![(1, 1)], "only the note of this comparison");
        let _ = store.delete_where(&fastdiff_annotations::Filter { under: Some(dir.to_path_buf()), include_resolved: true, ..Default::default() });
    }

    /// A branch switch outside fastdiff: the file tab works its comparison out again when the
    /// window gets the focus back.
    #[gpui::test]
    fn a_file_tab_follows_the_branch(cx: &mut TestAppContext) {
        let dir = TestDir::new("fastdiff-ws-test-branch-");
        let git = |args: &[&str]| assert!(std::process::Command::new("git").args(args).current_dir(&dir).output().unwrap().status.success());
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("a.txt"), "a\n").unwrap();
        git(&["add", "."]);
        git(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "one"]);
        git(&["branch", "other"]);
        std::fs::write(dir.join("a.txt"), "b\n").unwrap();
        test_app(cx, |_| {});
        let origin = Origin { paths: Vec::new(), repo: Some(dir.to_path_buf()), cached: false };
        let slot = std::rc::Rc::new(std::cell::RefCell::new(None));
        let s2 = slot.clone();
        let files = vec![FileSpec::Path(dir.join("a.txt")), FileSpec::Path(dir.join("a.txt"))];
        let (_, cx) = cx.add_window_view(move |window, cx| {
            let ws = cx.new(|cx| Workspace::new(Request::Files { files, labels: Vec::new() }, Some(origin), Args::default(), window, cx));
            *s2.borrow_mut() = Some(ws.clone());
            Root::new(ws, window, cx)
        });
        let ws: Entity<Workspace> = slot.borrow_mut().take().unwrap();
        cx.run_until_parked();
        let f = file_view(&ws, cx);
        let key = |cx: &mut gpui::VisualTestContext| cx.update(|_, cx| f.read(cx).comparison(cx).0.to_string());
        assert!(key(cx).ends_with("@main"), "{}", key(cx));
        git(&["checkout", "-q", "other"]);
        assert!(key(cx).ends_with("@main"), "kept until the window gets the focus back");
        let review = |cx: &mut gpui::VisualTestContext| cx.update(|_, cx| f.read(cx).review().map(|r| r.read(cx).key.to_string()));
        assert!(review(cx).is_some_and(|k| k.ends_with("@main")), "the tab's own review: {:?}", review(cx));
        cx.update(|_, cx| f.update(cx, |f, cx| f.recheck_comparison(cx)));
        cx.run_until_parked();
        assert!(key(cx).ends_with("@other"), "{}", key(cx));
        assert!(review(cx).is_some_and(|k| k.ends_with("@other")), "and its review: {:?}", review(cx));
    }

    /// gpui-component scrolls a popup menu with more than 20 entries (separators count).
    #[gpui::test]
    fn the_menus_fit_without_scrolling(cx: &mut TestAppContext) {
        test_app(cx, |_| {});
        for m in cx.update(|cx| menus::build(cx)) {
            assert!(m.items.len() <= 20, "{}: {} entries", m.name, m.items.len());
        }
        // Bookmarks grow with the list: Add, Manage, a separator, the bookmarks and More Bookmarks….
        const { assert!(4 + menus::MENU_BOOKMARKS <= 20) };
        let origin = Origin { paths: vec!["/tmp/menu-test-a".into(), "/tmp/menu-test-b".into()], repo: None, cached: false };
        let many: Vec<Bookmark> = (0..25).map(|i| Bookmark { id: 7700 + i, name: format!("Menu test {i}"), origin: origin.clone(), file: None, pane: 1, line: 0, mark: None }).collect();
        cx.update(|cx| state::update_bookmarks(cx, |v| v.extend(many)));
        let menus = cx.update(|cx| menus::build(cx));
        cx.update(|cx| state::update_bookmarks(cx, |v| v.retain(|b| !(7700..7725).contains(&b.id))));
        let bookmarks = menus.iter().find(|m| m.name.as_ref() == "Bookmarks").unwrap();
        assert!(bookmarks.items.len() <= 20, "{} entries", bookmarks.items.len());
        // The ones the menu leaves out are a click away.
        match bookmarks.items.last() {
            Some(gpui::MenuItem::Action { name, action, .. }) => {
                assert!(name.starts_with("More Bookmarks"), "{name}");
                assert!(action.partial_eq(&ManageBookmarks));
            }
            _ => panic!("no More Bookmarks… entry"),
        }
    }

    #[gpui::test]
    fn gutter_icon_lane(cx: &mut TestAppContext) {
        let files = [("g.rs", "a\nb\nc\nd\ne\n", "a\nB\nc\nd\nE\n")];
        let (ws, cx, dir) = tree_workspace(cx, "gutter", &files, true);
        let path = fastdiff_annotations::normalize_path(&dir.join("b/g.rs")).unwrap();
        let store = cx.update(|_, cx| annotations::store(cx).unwrap());
        let here = cx.update(|_, cx| {
            let (key, label) = annotations::active_comparison(ws.read(cx), cx).unwrap();
            store.comparison(&key, &label).unwrap().id
        });
        let add = |line: u32, kind| {
            store
                .add(fastdiff_annotations::NewAnnotation {
                    comparison: here.clone(),
                    path: path.clone(),
                    side: None,
                    line,
                    end_line: None,
                    anchor: String::new(),
                    body: format!("note {line}"),
                    kind,
                    author: "test".into(),
                    topic: Some("gutter-test".into()),
                    step: None,
                })
                .unwrap()
        };
        add(2, fastdiff_annotations::Kind::Explanation);
        add(5, fastdiff_annotations::Kind::Explanation);
        cx.update(|_, cx| annotations::changed(cx));
        let f = file_view(&ws, cx);
        let at = |cx: &mut VisualTestContext| cx.update(|_, cx| f.read(cx).cursor_location().map(|c| (c.0, c.1)));
        cx.simulate_keystrokes("ctrl-w l");
        assert_eq!(at(cx), Some((1, 1)));
        // F2 without problems: every item.
        cx.simulate_keystrokes("f2");
        assert_eq!(at(cx), Some((1, 4)));
        // With a problem, F2 goes only there.
        add(3, fastdiff_annotations::Kind::Issue);
        cx.update(|_, cx| annotations::changed(cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("f2");
        assert_eq!(at(cx), Some((1, 2)));
        cx.simulate_keystrokes("f2");
        assert_eq!(at(cx), Some((1, 2)), "the only problem, again");
        // Alt+Enter with one item opens it: the annotation dialog of the line.
        cx.simulate_keystrokes("alt-enter");
        cx.run_until_parked();
        assert!(cx.update(|window, cx| window.has_active_dialog(cx)));
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        // A second note on the same line: two items, so a menu.
        add(3, fastdiff_annotations::Kind::Note);
        cx.update(|_, cx| annotations::changed(cx));
        cx.run_until_parked();
        let items = cx.update(|_, cx| f.read(cx).gutter_on(1, 2));
        assert_eq!(items.len(), 2);
        assert!(items[0].starts_with("issue"), "the issue ranks first: {items:?}");
        cx.simulate_keystrokes("g .");
        cx.run_until_parked();
        assert!(cx.update(|window, cx| window.has_active_dialog(cx)));
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        // Vim K: the annotations of the line, nothing on a line without notes.
        cx.simulate_keystrokes("shift-k");
        cx.run_until_parked();
        assert!(cx.update(|window, cx| window.has_active_dialog(cx)), "K opens the notes of the line");
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        cx.simulate_keystrokes("g g");
        cx.simulate_keystrokes("shift-k");
        cx.run_until_parked();
        assert!(!cx.update(|window, cx| window.has_active_dialog(cx)), "no notes, no dialog");
        let _ = store.delete_where(&fastdiff_annotations::Filter { topic: Some("gutter-test".into()), include_resolved: true, ..Default::default() });
    }

    #[gpui::test]
    fn agents_give_a_tour(cx: &mut TestAppContext) {
        let files = [("x.rs", "a\nb\nc\n", "a\nB\nc\n"), ("y.rs", "1\n2\n", "1\n3\n")];
        let (ws, cx, dir) = tree_workspace(cx, "tour", &files, false);
        let call = |cx: &mut VisualTestContext, name: &str, args: serde_json::Value| {
            let r = std::ops::DerefMut::deref_mut(cx).update(|cx| crate::mcp::call_tool(name, &args, cx));
            cx.run_until_parked();
            r
        };
        let b = dir.join("b");
        let _ = call(cx, "delete_annotations", serde_json::json!({ "topic": "tour-test" }));
        // Without steps there is no tour.
        assert!(call(cx, "show_tour", serde_json::json!({ "topic": "tour-test" })).is_err());
        // Steps in the order given: y.rs first, then x.rs; a second call goes on after them.
        call(cx, "add_annotations", serde_json::json!({ "cwd": b, "topic": "tour-test", "tour": true, "notes": [
            { "file": "y.rs", "line": 2, "body": "Start here." },
            { "file": "x.rs", "line": 2, "body": "Then this." }] }))
        .unwrap();
        call(cx, "add_annotations", serde_json::json!({ "cwd": b, "topic": "tour-test", "tour": true, "notes": [
            { "file": "x.rs", "line": 3, "body": "And this." }] }))
        .unwrap();
        let r = call(cx, "show_tour", serde_json::json!({ "topic": "tour-test" })).unwrap();
        assert!(matches!(&r, fastdiff_mcp::ToolResult::Ok(t) if t.starts_with("Showing step 1 of 3 of the tour tour-test.")));
        let here = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|_, cx| {
                let w = ws.read(cx);
                let t = w.active_tour().map(|t| (t.index, t.steps.len()));
                let f = w.active_file_view(cx).and_then(|f| f.read(cx).cursor_location().map(|c| c.1));
                let file = w.active_tree().and_then(|t| t.read(cx).here(cx)).map(|h| h.0);
                (t, file, f)
            })
        };
        assert_eq!(here(cx), (Some((0, 3)), Some("y.rs".into()), Some(1)));
        assert!(cx.debug_bounds("tour-next").is_some(), "the card is shown");
        cx.simulate_keystrokes("alt-.");
        assert_eq!(here(cx), (Some((1, 3)), Some("x.rs".into()), Some(1)));
        cx.simulate_keystrokes("alt-.");
        assert_eq!(here(cx).0, Some((2, 3)));
        cx.simulate_keystrokes("alt-,");
        assert_eq!(here(cx).0, Some((1, 3)));
        let view = call(cx, "get_view", serde_json::json!({})).unwrap();
        assert!(matches!(&view, fastdiff_mcp::ToolResult::Json(v) if v["tour"]["step"] == 2));
        cx.simulate_keystrokes("escape");
        assert_eq!(here(cx).0, None, "Esc closes the tour");
        call(cx, "delete_annotations", serde_json::json!({ "topic": "tour-test" })).unwrap();
    }

    /// Two MCP clients share the window: each has its own tabs, its tour stays in its tab, and
    /// neither sees nor moves the other's.
    #[gpui::test]
    fn clients_keep_to_their_tabs(cx: &mut TestAppContext) {
        let files = [("x.rs", "a\nalpha_secret\nc\n", "a\nalpha_secret_2\nc\n"), ("y.rs", "1\n2\n", "1\nbeta_secret\n")];
        let (ws, cx, dir) = tree_workspace(cx, "clients", &files, false);
        let other = TestDir::new("fastdiff-clients-other-");
        for (side, t) in [("c", "o\n"), ("d", "p\n")] {
            std::fs::create_dir_all(other.join(side)).unwrap();
            std::fs::write(other.join(side).join("z.rs"), t).unwrap();
        }
        let call = |cx: &mut VisualTestContext, who: Option<&str>, name: &str, args: serde_json::Value| {
            let r = std::ops::DerefMut::deref_mut(cx).update(|cx| match who {
                Some(who) => crate::mcp::call_tool_for(name, &args, who, None, cx),
                None => crate::mcp::call_tool(name, &args, cx),
            });
            cx.run_until_parked();
            match r {
                Ok(fastdiff_mcp::ToolResult::Ok(t)) => serde_json::Value::String(t),
                Ok(fastdiff_mcp::ToolResult::Json(v)) => v,
                Ok(fastdiff_mcp::ToolResult::Err(e)) | Err(e) => panic!("{name}: {e}"),
            }
        };
        // (owner of the active tab, number of tabs, the tour of the active tab, its file)
        let here = |cx: &mut VisualTestContext| {
            cx.executor().advance_clock(std::time::Duration::from_millis(100));
            cx.run_until_parked();
            cx.update(|_, cx| {
                let w = ws.read(cx);
                let tour = w.active_tour().map(|t| (t.topic.clone(), t.index));
                let file = w.active_tree().and_then(|t| t.read(cx).here(cx)).map(|h| h.0);
                (w.tabs[w.active].owner.clone(), w.tabs.len(), tour, file)
            })
        };
        let card = |cx: &mut VisualTestContext| cx.debug_bounds("tour-next").is_some();
        let (a, b) = (Some("conn-a"), Some("conn-b"));
        let owner = |s: &str| Some(s.to_string());
        let mine = serde_json::json!({ "cwd": &*dir, "paths": ["a", "b"] });
        let _ = call(cx, None, "delete_annotations", serde_json::json!({ "topic": "clients-test" }));

        // A opens its comparison and starts a tour in it.
        call(cx, a, "show_diff", mine.clone());
        scanned(&ws, cx);
        assert_eq!(here(cx).0, owner("conn-a"));
        call(cx, a, "add_annotations", serde_json::json!({ "cwd": dir.join("b"), "topic": "clients-test", "tour": true, "notes": [
            { "file": "x.rs", "line": 2, "body": "First." }, { "file": "y.rs", "line": 2, "body": "Second." }] }));
        call(cx, a, "show_tour", serde_json::json!({ "topic": "clients-test" }));
        assert_eq!(here(cx), (owner("conn-a"), 2, Some(("clients-test".into(), 0)), Some("x.rs".into())));
        assert!(card(cx));

        // B shows other folders: its tab comes forward, A's tour pauses in A's tab.
        call(cx, b, "show_diff", serde_json::json!({ "cwd": &*other, "paths": ["c", "d"] }));
        scanned(&ws, cx);
        assert_eq!(here(cx), (owner("conn-b"), 3, None, Some("z.rs".into())));
        assert!(!card(cx), "the card of A's tour stays off B's tab");

        // B sees A's tab only as another session: no title, path, tour or text of it.
        let view = call(cx, b, "get_view", serde_json::json!({}));
        let text = view.to_string();
        let a_root = dir.display().to_string();
        assert!(!text.contains(&a_root) && !text.contains("secret") && !text.contains("clients-test"), "{text}");
        let foreign: Vec<_> = view["tabs"].as_array().unwrap().iter().filter(|t| t["foreign"] == true).collect();
        assert_eq!(foreign.len(), 1, "{view}");
        assert_eq!(foreign[0], &serde_json::json!({ "title": "another session", "active": false, "foreign": true }));
        assert_eq!(view["comparison"]["selected_file"], "z.rs", "{view}");
        assert!(view["tour"].is_null(), "{view}");

        // A's view describes A's tab, though B's is active; B's tab is foreign to A.
        let view = call(cx, a, "get_view", serde_json::json!({}));
        assert_eq!(view["tour"]["step"], 1, "{view}");
        assert_eq!(view["comparison"]["selected_file"], "x.rs", "{view}");
        assert!(!view.to_string().contains(&other.display().to_string()), "{view}");
        assert_eq!(view["tabs"][2]["foreign"], true, "{view}");

        // The user goes back to A's tab: the card comes back at the same step.
        cx.update(|window, cx| ws.update(cx, |w, cx| w.activate(1, window, cx)));
        assert_eq!(here(cx).2, Some(("clients-test".into(), 0)));
        assert!(card(cx));
        cx.simulate_keystrokes("alt-.");
        assert_eq!(here(cx), (owner("conn-a"), 3, Some(("clients-test".into(), 1)), Some("y.rs".into())));

        // A's goto while B's tab is active goes to A's tab, not into B's.
        cx.update(|window, cx| ws.update(cx, |w, cx| w.activate(2, window, cx)));
        assert_eq!(here(cx).0, owner("conn-b"));
        call(cx, a, "goto", serde_json::json!({ "cwd": dir.join("b"), "file": "x.rs", "line": 3 }));
        assert_eq!(here(cx), (owner("conn-a"), 3, Some(("clients-test".into(), 1)), Some("x.rs".into())));
        // B's tour can't go into A's tab either: the user's own tab of the folders shows it.
        call(cx, b, "show_tour", serde_json::json!({ "topic": "clients-test", "cwd": dir.join("b") }));
        let (who, tabs, tour, _) = here(cx);
        assert_eq!((who, tabs, tour), (None, 3, Some(("clients-test".into(), 0))));
        let a_tour = cx.update(|_, cx| ws.read(cx).tabs[1].tour.as_ref().map(|t| (t.owner.clone(), t.index)));
        assert_eq!(a_tour, Some((owner("conn-a"), 1)), "A's tour is untouched");
        // A's tour now lands in the same tab of the user's: it replaces B's there and says so.
        let r = call(cx, a, "show_tour", serde_json::json!({ "topic": "clients-test", "cwd": dir.join("b") }));
        assert!(r.as_str().unwrap().contains("replaced"), "{r}");
        assert_eq!(here(cx).0, None);

        // The same comparison from B: a tab of its own, A's is not taken over.
        call(cx, b, "show_diff", mine.clone());
        let owners = cx.update(|_, cx| ws.read(cx).tabs.iter().map(|t| t.owner.clone()).collect::<Vec<_>>());
        assert_eq!(here(cx).0, owner("conn-b"));
        assert_eq!(owners.iter().filter(|o| o.as_deref() == Some("conn-a")).count(), 1, "{owners:?}");

        // A bookmark in B's folders: B lists it, A doesn't.
        let origin = Origin { paths: vec![other.join("c").display().to_string(), other.join("d").display().to_string()], repo: None, cached: false };
        let mark = Bookmark { id: 4343, name: "Clients test mark".into(), origin, file: Some("z.rs".into()), pane: 1, line: 0, mark: None };
        cx.update(|_, cx| state::update_bookmarks(cx, |v| v.push(mark)));
        let listed = |v: &serde_json::Value| v["bookmarks"].as_array().unwrap().iter().any(|b| b["id"] == 4343);
        assert!(listed(&call(cx, b, "get_view", serde_json::json!({}))));
        assert!(!listed(&call(cx, a, "get_view", serde_json::json!({}))));
        // goto knows only the bookmarks get_view shows.
        call(cx, b, "goto", serde_json::json!({ "bookmark": "Clients test mark" }));
        let err = std::ops::DerefMut::deref_mut(cx)
            .update(|cx| crate::mcp::call_tool_for("goto", &serde_json::json!({ "bookmark": "Clients test mark" }), "conn-a", None, cx))
            .unwrap_err();
        assert!(!err.contains("Clients test mark"), "{err}");

        // A call without a client sees every tab and bookmark, as before.
        let view = call(cx, None, "get_view", serde_json::json!({}));
        assert!(view["tabs"].as_array().unwrap().iter().all(|t| t["foreign"].is_null()), "{view}");
        assert!(view.to_string().contains(&a_root) && listed(&view));
        cx.update(|_, cx| state::update_bookmarks(cx, |v| v.retain(|b| b.id != 4343)));

        // A's connection ends: its tabs stay its own, still foreign to B.
        std::ops::DerefMut::deref_mut(cx).update(|cx| crate::mcp::end_connection("conn-a", cx));
        assert!(cx.update(|_, cx| ws.read(cx).owner_ended("conn-a")));
        let view = call(cx, b, "get_view", serde_json::json!({}));
        assert_eq!(view["tabs"][1]["foreign"], true, "{view}");
        call(cx, None, "delete_annotations", serde_json::json!({ "topic": "clients-test" }));
    }

    /// One tab needs no tab bar, unless it is an agent's: its label says whose it is.
    #[gpui::test]
    fn an_agents_only_tab_keeps_the_tab_bar(cx: &mut TestAppContext) {
        let files = [("x.rs", "a\n", "b\n")];
        let (ws, cx, dir) = tree_workspace(cx, "only-tab", &files, false);
        assert!(cx.debug_bounds("tab:0").is_none(), "the user's only tab: no tab bar");
        let args = serde_json::json!({ "paths": ["a", "b"] });
        let r = std::ops::DerefMut::deref_mut(cx).update(|cx| crate::mcp::call_tool_for("show_diff", &args, "s1", Some(&dir), cx));
        assert!(matches!(r, Ok(fastdiff_mcp::ToolResult::Ok(_))), "{r:?}");
        cx.run_until_parked();
        cx.update(|window, cx| ws.update(cx, |w, cx| w.close(0, window, cx)));
        cx.run_until_parked();
        assert_eq!(cx.update(|_, cx| ws.read(cx).tabs.iter().map(|t| t.owner.clone()).collect::<Vec<_>>()), [Some("s1".to_string())]);
        assert!(cx.debug_bounds("tab-label:0").is_some(), "the agent's only tab shows its label");
    }

    /// A session's tabs carry its label, its folder is the default cwd, and after a reconnect
    /// from the same folder the new connection takes its tabs back.
    #[gpui::test]
    fn sessions_have_labels_and_come_back(cx: &mut TestAppContext) {
        let files = [("x.rs", "a\n", "b\n")];
        let (ws, cx, dir) = tree_workspace(cx, "sessions", &files, false);
        let other = TestDir::new("fastdiff-sessions-other-");
        let call = |cx: &mut VisualTestContext, who: &str, cwd: Option<&std::path::Path>, name: &str, args: serde_json::Value| {
            let r = std::ops::DerefMut::deref_mut(cx).update(|cx| crate::mcp::call_tool_for(name, &args, who, cwd, cx));
            cx.run_until_parked();
            match r {
                Ok(fastdiff_mcp::ToolResult::Ok(t)) => Ok(serde_json::Value::String(t)),
                Ok(fastdiff_mcp::ToolResult::Json(v)) => Ok(v),
                Ok(fastdiff_mcp::ToolResult::Err(e)) | Err(e) => Err(e),
            }
        };
        let owners = |cx: &mut VisualTestContext| cx.update(|_, cx| ws.read(cx).tabs.iter().map(|t| t.owner.clone()).collect::<Vec<_>>());
        let label = |cx: &mut VisualTestContext, ix: usize| cx.update(|_, cx| ws.read(cx).tab_label(ix));
        let folder = dir.file_name().unwrap().to_string_lossy().into_owned();

        // No cwd argument: relative paths are taken from the client's folder, and its tab
        // shows the folder's name.
        call(cx, "s1", Some(&dir), "show_diff", serde_json::json!({ "paths": ["a", "b"] })).unwrap();
        assert_eq!(owners(cx), [None, Some("s1".to_string())]);
        assert_eq!(label(cx, 1), Some(folder.clone()));
        assert_eq!(label(cx, 0), None, "the user's tab has no label");
        assert!(cx.debug_bounds("tab-label:1").is_some() && cx.debug_bounds("tab-label:0").is_none());
        let view = call(cx, "s1", Some(&dir), "get_view", serde_json::json!({})).unwrap();
        assert_eq!(view["tabs"][1]["label"], folder.as_str(), "{view}");
        // A client folder that doesn't exist is no default: the window's own folder is.
        let missing = dir.join("no-such-folder");
        assert!(call(cx, "s9", Some(&missing), "show_diff", serde_json::json!({ "paths": ["a", "b"] })).is_err());

        // The label argument overrides the folder's name, on the tabs and in the status.
        call(cx, "s1", Some(&dir), "set_status", serde_json::json!({ "message": "Reading", "label": "release" })).unwrap();
        assert_eq!(label(cx, 1).as_deref(), Some("release"));
        let status = cx.update(|_, cx| cx.global::<agent_status::Statuses>().list().iter().find(|s| s.key == "s1").and_then(|s| s.label.clone()));
        assert_eq!(status.as_deref(), Some("release"));
        assert_eq!(cx.update(|_, cx| ws.read(cx).client_session("s1")).as_deref(), Some("s-s1"), "with its session");
        call(cx, "s1", Some(&dir), "set_status", serde_json::json!({ "done": true })).unwrap();

        // Labels are one line without control characters, at most 32 characters; an empty one
        // leaves the folder's name.
        call(cx, "s1", Some(&dir), "show_diff", serde_json::json!({ "paths": ["a", "b"], "label": "  two\nlines\u{7} " })).unwrap();
        assert_eq!(label(cx, 1).as_deref(), Some("two lines"));
        call(cx, "s1", Some(&dir), "show_diff", serde_json::json!({ "paths": ["a", "b"], "label": "é".repeat(40) })).unwrap();
        assert_eq!(label(cx, 1), Some("é".repeat(32)));
        call(cx, "s7", Some(&dir), "set_status", serde_json::json!({ "message": "x", "label": " \n\u{1b} " })).unwrap();
        assert_eq!(cx.update(|_, cx| ws.read(cx).client_label("s7")), Some(folder.clone()));
        call(cx, "s7", Some(&dir), "set_status", serde_json::json!({ "done": true })).unwrap();

        // s1's connection ends. A session that was there before (s7), one from another folder
        // and one that only looks (get_view) don't take its tab.
        std::ops::DerefMut::deref_mut(cx).update(|cx| crate::mcp::end_connection("s1", cx));
        call(cx, "s2", Some(&other), "show_diff", serde_json::json!({ "cwd": &*dir, "paths": ["a", "b"] })).unwrap();
        call(cx, "s7", Some(&dir), "goto", serde_json::json!({ "file": "b/x.rs" })).unwrap();
        let view = call(cx, "s3", Some(&dir), "get_view", serde_json::json!({})).unwrap();
        assert_eq!(owners(cx), [None, Some("s1".to_string()), Some("s2".to_string())]);
        assert_eq!(view["tabs"][1]["foreign"], true, "{view}");
        // A new session from the same folder shows the same comparison: it takes the tab over.
        call(cx, "s3", Some(&dir), "show_diff", serde_json::json!({ "paths": ["a", "b"] })).unwrap();
        assert_eq!(owners(cx), [None, Some("s3".to_string()), Some("s2".to_string())]);
        assert_eq!(cx.update(|_, cx| ws.read(cx).active), 1);
        assert!(!cx.update(|_, cx| ws.read(cx).owner_ended("s1")), "s1 is forgotten once its tabs are taken over");

        // s3 ends too. A new session from its folder that has no tab of its own takes s3's tab
        // over when a tool needs a tab (goto), and goes on there.
        std::ops::DerefMut::deref_mut(cx).update(|cx| crate::mcp::end_connection("s3", cx));
        cx.update(|window, cx| ws.update(cx, |w, cx| w.activate(2, window, cx)));
        call(cx, "s4", Some(&dir), "goto", serde_json::json!({ "file": "b/x.rs" })).unwrap();
        assert_eq!(owners(cx), [None, Some("s4".to_string()), Some("s2".to_string())]);
        assert_eq!(cx.update(|_, cx| ws.read(cx).active), 1);
    }

    /// The tour card moves by its header, stays inside the comparison area, keeps its place in
    /// the settings and goes back with a double click; the tour and the focus stay as they are.
    #[gpui::test]
    fn the_tour_card_moves(cx: &mut TestAppContext) {
        let files = [("x.rs", "a\nb\nc\n", "a\nB\nc\n")];
        let (ws, cx, dir) = tree_workspace(cx, "card", &files, false);
        cx.simulate_resize(size(px(1400.0), px(900.0)));
        let call = |cx: &mut VisualTestContext, name: &str, args: serde_json::Value| {
            let r = std::ops::DerefMut::deref_mut(cx).update(|cx| crate::mcp::call_tool(name, &args, cx));
            cx.run_until_parked();
            r.unwrap()
        };
        let b = dir.join("b");
        let _ = std::ops::DerefMut::deref_mut(cx).update(|cx| crate::mcp::call_tool("delete_annotations", &serde_json::json!({ "topic": "card-test" }), cx));
        call(cx, "add_annotations", serde_json::json!({ "cwd": b, "topic": "card-test", "tour": true, "notes": [
            { "file": "x.rs", "line": 2, "body": "One." }, { "file": "x.rs", "line": 3, "body": "Two." }] }));
        call(cx, "show_tour", serde_json::json!({ "topic": "card-test", "cwd": b }));
        // Let the card fly in.
        let settle = |cx: &mut VisualTestContext| {
            cx.executor().advance_clock(std::time::Duration::from_secs(1));
            cx.run_until_parked();
        };
        settle(cx);
        let card = |cx: &mut VisualTestContext| cx.debug_bounds("tour-card").expect("the card is shown");
        let saved = |cx: &mut VisualTestContext| cx.update(|_, cx| state::settings(cx).tour_card);
        let focused = |cx: &mut VisualTestContext| cx.update(|window, cx| window.focused(cx));
        let step = |cx: &mut VisualTestContext| cx.update(|_, cx| ws.read(cx).active_tour().map(|t| t.index));
        let (before, focus) = (card(cx), focused(cx));
        assert_eq!(saved(cx), None);
        let drag = |cx: &mut VisualTestContext, by: gpui::Point<gpui::Pixels>| {
            let from = cx.debug_bounds("tour-header").unwrap().center();
            cx.simulate_mouse_down(from, MouseButton::Left, gpui::Modifiers::default());
            for k in 1..=4 {
                cx.simulate_mouse_move(from + by * (k as f32 / 4.0), MouseButton::Left, gpui::Modifiers::default());
            }
            cx.simulate_mouse_up(from + by, MouseButton::Left, gpui::Modifiers::default());
            settle(cx);
        };

        // 200 px left and 100 down.
        drag(cx, gpui::point(px(-200.0), px(100.0)));
        let moved = card(cx);
        assert_eq!(moved.origin - before.origin, gpui::point(px(-200.0), px(100.0)));
        let pos = saved(cx).expect("the place is saved");
        assert_eq!((pos.right, pos.top), (cards::TOUR_DEFAULT.right + 200.0, cards::TOUR_DEFAULT.top + 100.0));
        assert_eq!((step(cx), focused(cx)), (Some(0), focus.clone()), "moving changes neither the step nor the focus");

        // Far up and to the right: it stops at the edges of the comparison area.
        let area = cx.update(|_, cx| ws.read(cx).main_size.get());
        drag(cx, gpui::point(px(3000.0), px(-3000.0)));
        let pos = saved(cx).unwrap();
        assert_eq!((pos.right, pos.top), (0.0, 0.0));
        // Far to the left: the whole card stays in the area.
        drag(cx, gpui::point(px(-5000.0), px(0.0)));
        assert_eq!(saved(cx).unwrap().right, f32::from(area.width) - cards::TOUR_WIDTH);
        // The window gets narrower: the card moves along and stays inside.
        cx.simulate_resize(size(px(1000.0), px(900.0)));
        settle(cx);
        let area = cx.update(|_, cx| ws.read(cx).main_size.get());
        let pos = cx.update(|_, cx| ws.read(cx).tour_card_pos(cx));
        assert_eq!(pos.right, f32::from(area.width) - cards::TOUR_WIDTH);
        assert!(card(cx).origin.x >= px(0.0));

        // A double click on the header puts it back.
        let header = cx.debug_bounds("tour-header").unwrap().center();
        cx.simulate_event(gpui::MouseDownEvent { button: MouseButton::Left, position: header, modifiers: Default::default(), click_count: 2, first_mouse: false });
        cx.simulate_event(gpui::MouseUpEvent { button: MouseButton::Left, position: header, modifiers: Default::default(), click_count: 2 });
        settle(cx);
        assert_eq!(saved(cx), None);
        assert_eq!(cx.update(|_, cx| ws.read(cx).tour_card_pos(cx)), cards::TOUR_DEFAULT);
        assert_eq!(step(cx), Some(0));

        // The buttons still work with the mouse, also with a hand that shakes a little, and
        // never move the card.
        let click = |cx: &mut VisualTestContext, selector: &'static str| {
            let at = cx.debug_bounds(selector).unwrap().center();
            cx.simulate_mouse_down(at, MouseButton::Left, gpui::Modifiers::default());
            cx.simulate_mouse_move(at + gpui::point(px(4.0), px(3.0)), MouseButton::Left, gpui::Modifiers::default());
            cx.simulate_mouse_up(at + gpui::point(px(4.0), px(3.0)), MouseButton::Left, gpui::Modifiers::default());
            settle(cx);
        };
        let place = card(cx).origin;
        click(cx, "tour-next");
        assert_eq!((step(cx), card(cx).origin), (Some(1), place));
        click(cx, "tour-close");
        assert_eq!(step(cx), None, "× closes the tour");
        assert_eq!(saved(cx), None);
        call(cx, "delete_annotations", serde_json::json!({ "topic": "card-test" }));
    }

    #[gpui::test]
    fn agents_go_to_lines_notes_and_bookmarks(cx: &mut TestAppContext) {
        let files = [("x.rs", "a\nb\nc\nd\n", "a\nB\nc\nd\n"), ("y.rs", "1\n2\n3\n", "1\n2\nthree\n")];
        let (ws, cx, dir) = tree_workspace(cx, "goto", &files, false);
        let call = |cx: &mut VisualTestContext, args: serde_json::Value| {
            let r = std::ops::DerefMut::deref_mut(cx).update(|cx| crate::mcp::call_tool("goto", &args, cx));
            cx.run_until_parked();
            r
        };
        let here = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                let w = ws.read(cx);
                let line = w.active_file_view(cx).and_then(|f| f.read(cx).cursor_location().map(|c| c.1));
                let file = w.active_tree().and_then(|t| t.read(cx).here(cx)).map(|h| h.0);
                (w.tabs.len(), file, line)
            })
        };
        let b = dir.join("b");
        // A file and line of the open comparison: no new tab.
        call(cx, serde_json::json!({ "cwd": b, "file": "y.rs", "line": 3 })).unwrap();
        assert_eq!(here(cx), (1, Some("y.rs".into()), Some(2)));
        // An annotation by id.
        let added = std::ops::DerefMut::deref_mut(cx).update(|cx| {
            crate::mcp::call_tool(
                "add_annotations",
                &serde_json::json!({ "cwd": b, "topic": "goto-test", "notes": [{ "file": "x.rs", "line": 4, "body": "Here." }] }),
                cx,
            )
        });
        let Ok(fastdiff_mcp::ToolResult::Json(ids)) = added else { panic!("{added:?}") };
        call(cx, serde_json::json!({ "annotation": ids["ids"][0] })).unwrap();
        assert_eq!(here(cx), (1, Some("x.rs".into()), Some(3)));
        // Errors: nothing or two targets, a missing file, an unknown bookmark.
        assert!(call(cx, serde_json::json!({})).is_err());
        assert!(call(cx, serde_json::json!({ "cwd": b, "file": "x.rs", "annotation": 1 })).is_err());
        assert!(call(cx, serde_json::json!({ "cwd": b, "file": "nope.rs" })).is_err());
        let none = call(cx, serde_json::json!({ "bookmark": "nothing" })).unwrap_err();
        assert!(none.contains("bookmark"), "{none}");
        // A bookmark by part of its name: opens its comparison at its line.
        let origin = crate::config::Origin {
            paths: vec![dir.join("a").display().to_string(), b.display().to_string()],
            repo: None,
            cached: false,
        };
        cx.update(|_, cx| {
            state::update_bookmarks(cx, |v| {
                v.push(crate::config::Bookmark {
                    id: 4242,
                    name: "Goto test mark".into(),
                    origin,
                    file: Some("y.rs".into()),
                    pane: 1,
                    line: 1,
                    mark: None,
                })
            })
        });
        let r = call(cx, serde_json::json!({ "bookmark": "goto test" })).unwrap();
        assert!(matches!(&r, fastdiff_mcp::ToolResult::Ok(t) if t.starts_with("Showing bookmark Goto test mark")), "{r:?}");
        // The bookmark's comparison opened in a new tab: its file shows once the scan found it.
        scanned(&ws, cx);
        let (tabs, file, line) = here(cx);
        assert_eq!((tabs, file.as_deref(), line), (2, Some("y.rs"), Some(1)));
        cx.update(|_, cx| state::update_bookmarks(cx, |v| v.retain(|b| b.id != 4242)));
        std::ops::DerefMut::deref_mut(cx)
            .update(|cx| crate::mcp::call_tool("delete_annotations", &serde_json::json!({ "topic": "goto-test" }), cx))
            .unwrap();
    }

    #[gpui::test]
    fn topics_belong_to_a_project(cx: &mut TestAppContext) {
        let files = [("x.rs", "a\nb\n", "a\nB\n")];
        let (ws, cx, dir) = tree_workspace(cx, "topics", &files, false);
        // A second project with the same topic.
        let other = TestDir::new("fastdiff-topics-other-");
        std::fs::write(other.join("y.rs"), "1\n2\n").unwrap();
        let call = |cx: &mut VisualTestContext, name: &str, args: serde_json::Value| {
            let r = std::ops::DerefMut::deref_mut(cx).update(|cx| crate::mcp::call_tool(name, &args, cx));
            cx.run_until_parked();
            r
        };
        let b = dir.join("b");
        let other_path = other.to_path_buf();
        for (cwd, file) in [(&b, "x.rs"), (&other_path, "y.rs")] {
            call(cx, "add_annotations", serde_json::json!({ "cwd": cwd, "topic": "same-topic", "tour": true, "notes": [
                { "file": file, "line": 2, "body": "One." }, { "file": file, "line": 1, "body": "Two." }] }))
            .unwrap();
        }
        // Steps are numbered per project, and the tour of the open comparison is its own.
        let r = call(cx, "show_tour", serde_json::json!({ "topic": "same-topic" })).unwrap();
        assert!(matches!(&r, fastdiff_mcp::ToolResult::Ok(t) if t.contains("step 1 of 2")), "{r:?}");
        let root = cx.update(|_, cx| ws.read(cx).active_tour().and_then(|t| t.root.clone()));
        assert_eq!(root, Some(annotations::project_root(&b)));
        // Deleting the topic with a cwd leaves the other project alone.
        call(cx, "delete_annotations", serde_json::json!({ "cwd": b, "topic": "same-topic" })).unwrap();
        let left = call(cx, "list_annotations", serde_json::json!({ "topic": "same-topic" })).unwrap();
        let fastdiff_mcp::ToolResult::Json(left) = left else { panic!() };
        let left = left["annotations"].as_array().unwrap().clone();
        assert_eq!(left.len(), 2);
        assert!(left.iter().all(|a| a["path"].as_str().unwrap().contains("topics-other")));
        call(cx, "delete_annotations", serde_json::json!({ "topic": "same-topic" })).unwrap();
    }

    #[gpui::test]
    fn command_palette_runs_menu_commands(cx: &mut TestAppContext) {
        let files = [("x.txt", "1\n", "2\n")];
        let (ws, cx, _dir) = tree_workspace(cx, "palette", &files, false);
        let cmds = cx.update(|window, cx| palette::commands(window.focused(cx).as_ref(), window, cx));
        let find = |label: &str| cmds.iter().find(|c| c.label == label).map(|c| c.keys.clone());
        assert_eq!(find("Review › Annotations › Annotations…").as_deref(), Some("Ctrl+Shift+A"), "with its keys");
        assert!(find("Review › Annotations › Clear Agent Notes…").is_some());
        assert!(find("Edit › Annotations…").is_none(), "annotations moved to Review");
        assert!(find("Edit › Next Problem").is_some());
        assert!(find("View › Command Palette…").is_some());
        cx.simulate_keystrokes("ctrl-shift-p");
        cx.run_until_parked();
        assert!(cx.update(|window, cx| window.has_active_dialog(cx)));
        cx.simulate_input("annotations ctrl+shift+a");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let title = cx.update(|window, cx| window.has_active_dialog(cx));
        assert!(title, "the annotation list replaced the palette");
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
        assert_eq!(state(&ws, cx).0.len(), 1);
    }

    #[gpui::test]
    fn agents_show_a_subset_and_annotate(cx: &mut TestAppContext) {
        let files = [("x.rs", "a\nb\n", "a\nB\n"), ("y.rs", "1\n", "2\n"), ("z.rs", "1\n", "3\n")];
        let (ws, cx, dir) = tree_workspace(cx, "mcp", &files, false);
        let (a, b) = (dir.join("a").display().to_string(), dir.join("b").display().to_string());
        let call = |cx: &mut VisualTestContext, name: &str, args: serde_json::Value| {
            let r = std::ops::DerefMut::deref_mut(cx).update(|cx| crate::mcp::call_tool(name, &args, cx));
            cx.run_until_parked();
            match r {
                Ok(fastdiff_mcp::ToolResult::Ok(t)) => t,
                Ok(fastdiff_mcp::ToolResult::Json(v)) => v.to_string(),
                Ok(fastdiff_mcp::ToolResult::Err(e)) | Err(e) => panic!("{name}: {e}"),
            }
        };
        // A new tab with two of three files hidden, the cursor on y.rs line 1; asking again
        // switches to that tab instead of opening another.
        let args = serde_json::json!({ "paths": [a, b], "files": ["y.rs"], "file": "y.rs", "line": 1 });
        let r = call(cx, "show_diff", args.clone());
        assert!(r.starts_with("Showing"), "{r}");
        scanned(&ws, cx);
        assert_eq!(state(&ws, cx).0.len(), 2);
        cx.update(|window, cx| ws.update(cx, |w, cx| w.select_tab(0, window, cx)));
        call(cx, "show_diff", args);
        assert_eq!((state(&ws, cx).0.len(), state(&ws, cx).1), (2, 1));
        cx.update(|window, cx| ws.update(cx, |w, cx| w.close(0, window, cx)));
        cx.run_until_parked();
        assert!(cx.debug_bounds("tree-row:x.rs").is_none());
        assert!(cx.debug_bounds("tree-row:y.rs").is_some());
        assert!(cx.debug_bounds("show-hidden-files").is_some(), "the bar offers to show them again");
        let view = call(cx, "get_view", serde_json::json!({}));
        assert!(view.contains("y.rs"), "{view}");
        // Notes go in by path relative to cwd; deleting needs a filter.
        let r = call(cx, "add_annotations", serde_json::json!({ "cwd": dir.join("b"), "topic": "mcp-test",
            "notes": [{ "file": "y.rs", "line": 1, "body": "Two now.", "kind": "issue" }] }));
        assert!(r.contains("ids"), "{r}");
        let f = file_view(&ws, cx);
        // Without `comparison` or `paths`, the notes go to the comparison of the tab in front.
        assert_eq!(cx.update(|_, cx| f.read(cx).note_lines()), vec![(1, 0)]);
        let badge = cx.update(|_, cx| ws.read(cx).active_tree().map(|t| t.read(cx).note_count("y.rs")));
        assert_eq!(badge, Some(Some(1)), "the navigator counts it too");
        assert!(std::ops::DerefMut::deref_mut(cx).update(|cx| crate::mcp::call_tool("delete_annotations", &serde_json::json!({}), cx)).is_err());
        let r = call(cx, "delete_annotations", serde_json::json!({ "topic": "mcp-test" }));
        assert!(r.starts_with("Deleted 1 annotation.\n(comparison c-"), "{r}");
        assert!(cx.update(|_, cx| f.read(cx).note_lines()).is_empty());
        // Show all again.
        let bar = cx.debug_bounds("show-hidden-files").unwrap().center();
        cx.simulate_click(bar, gpui::Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("tree-row:x.rs").is_some());
    }
}
