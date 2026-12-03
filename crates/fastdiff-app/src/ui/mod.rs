//! GPUI front end.

mod actions;
mod bookmarks;
mod colors;
mod command;
mod definitions;
mod file_view;
mod goto_file;
mod menu_bar;
mod menus;
mod search;
mod settings_dialog;
mod shortcuts;
mod start;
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
gpui_kit_assets::icon_assets!(ExtraIcons, [BetweenHorizontalStart, Columns2, FoldVertical, Pilcrow, Rows2, Space, TextWrap, ListTree, List, Eye, EyeOff, ChevronsUpDown, ChevronsDownUp, Scale, RefreshCw, CaseSensitive, Search]);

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

pub fn run(request: Request, origin: Option<Origin>, args: Args) {
    let app = gpui_platform::application().with_assets(AppAssets);
    app.run(move |cx: &mut App| {
        gpui_component::init(cx);
        state::init(cx);
        actions::bind(cx);
        menus::install(cx);
        cx.on_action(|_: &Quit, cx| cx.quit());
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
        let window = cx.open_window(options, |window, cx| {
            let ws = cx.new(|cx| Workspace::new(request, origin, args, window, cx));
            cx.new(|cx| Root::new(ws, window, cx))
        });
        if let Err(e) = window {
            eprintln!("fastdiff: cannot open window: {e:#}");
            cx.quit();
            return;
        }
        state::apply_appearance(cx);
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        cx.activate(true);
    });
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
            TabView::Tree(v) => match v.read(cx).file_view() {
                Some(f) => f.clone().into_any_element(),
                None => div()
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
    _subs: Vec<gpui::Subscription>,
}

impl Workspace {
    fn new(request: Request, origin: Option<Origin>, args: Args, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let appearance_sub = cx.observe_window_appearance(window, |_, _, cx| {
            if state::settings(cx).theme_mode == config::ThemeMode::System {
                cx.defer(state::apply_appearance);
            }
        });
        let activation_sub = cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() && state::settings(cx).reload_on_focus {
                this.check_external_changes(cx);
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
            _subs: vec![appearance_sub, activation_sub, state_sub],
        };
        this.open(request, origin, window, cx);
        // Debug builds: open a dialog at startup for screenshots (FASTDIFF_DEBUG_OPEN=settings|…).
        #[cfg(debug_assertions)]
        if let Ok(what) = std::env::var("FASTDIFF_DEBUG_OPEN") {
            let action: Box<dyn gpui::Action> = match what.as_str() {
                "settings" => Box::new(OpenSettings),
                "bookmarks" => Box::new(ManageBookmarks),
                "add-bookmark" => Box::new(AddBookmark),
                "shortcuts" => Box::new(ShowShortcuts),
                "inline" => Box::new(ToggleInline),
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
                Tab { title: "New comparison".into(), view: TabView::Start(view), origin: None, tree: None, path: None }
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
                Tab { title: title.into(), view: TabView::File(view), origin: origin.clone(), tree: None, path: None }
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
                Tab { title: title.into(), view: TabView::Tree(view.clone()), origin: origin.clone(), tree: Some(view), path: None }
            }
        };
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
        let view = cx.new(|cx| {
            let mut v = FileDiffView::new(files, labels, file_opts, cx);
            v.set_bookmark_key(origin, key);
            v
        });
        // No origin: the tab is not a stored comparison of its own (recent list, dedup).
        let ix = (self.active + 1).min(self.tabs.len());
        self.tabs.insert(
            ix,
            Tab { title: title.into(), view: TabView::File(view), origin: None, tree: Some(tree.clone()), path: Some(path) },
        );
        self.select_tab(ix, window, cx);
    }

    /// The navigator previews another file: show the comparison's own tab (keeping the focus).
    fn show_preview(&mut self, tree: &Entity<TreeView>, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ix) = self.tabs.iter().position(|t| matches!(&t.view, TabView::Tree(v) if v == tree)) {
            self.select_tab(ix, window, cx);
        }
        cx.notify();
    }

    /// The navigator beside the active tab, if it belongs to a folder or git comparison.
    fn active_tree(&self) -> Option<Entity<TreeView>> {
        self.tabs.get(self.active).and_then(|t| t.tree.clone())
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
        if let Some(ix) = self.tabs.iter().position(|t| t.origin.as_ref() == Some(&origin)) {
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
            self.active = ix;
            window.set_window_title(&format!("{} — fastdiff", self.tabs[ix].title));
            cx.notify();
        }
    }

    /// Close tab `ix`. A folder or git comparison closes with the files kept open from it.
    fn close(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(ix) else { return };
        let gone: Vec<usize> = match &tab.view {
            TabView::Tree(t) => {
                let t = t.clone();
                (0..self.tabs.len()).filter(|&i| i == ix || self.tabs[i].tree.as_ref() == Some(&t)).collect()
            }
            _ => vec![ix],
        };
        let active_closed = gone.contains(&self.active);
        let before = |i: usize| gone.iter().filter(|&&g| g < i).count();
        let (new_active, pos) = (self.active - before(self.active), ix - before(ix));
        for &i in gone.iter().rev() {
            self.tabs.remove(i);
        }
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
    fn active_file_view(&self, cx: &App) -> Option<Entity<FileDiffView>> {
        match self.tabs.get(self.active).map(|t| &t.view) {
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

    fn refresh(&mut self, cx: &mut Context<Self>) {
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
        let main = v_flex()
            .size_full()
            .when(self.tabs.len() > 1, |el| el.child(self.render_tabs(cx)))
            .child(div().flex_1().min_h_0().children(content));
        // The navigator of a folder or git comparison stays beside all of its tabs.
        let body = match self.active_tree() {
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
            .on_action(cx.listener(|this, _: &Refresh, _, cx| this.refresh(cx)))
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
        let dir = std::env::temp_dir().join(format!("fastdiff-test-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // SAFETY: set once, before any test reads it.
        unsafe { std::env::set_var("FASTDIFF_CONFIG_DIR", &dir) };
    });
    cx.update(|cx| {
        gpui_component::init(cx);
        state::init(cx);
        actions::bind(cx);
        menus::install(cx);
        gpui::BorrowAppContext::update_global::<state::AppState, _>(cx, |s, _| settings(&mut s.settings));
    });
}

#[cfg(test)]
mod ui_tests {
    use super::*;
    use crate::input::TreeSpec;
    use gpui::{TestAppContext, VisualTestContext};
    use std::sync::Arc;

    /// A workspace with a folder comparison of `files` (path, left text, right text).
    fn tree_workspace<'a>(
        cx: &'a mut TestAppContext,
        name: &str,
        files: &[(&str, &str, &str)],
        vim: bool,
    ) -> (Entity<Workspace>, &'a mut VisualTestContext, PathBuf) {
        let dir = std::env::temp_dir().join(format!("fastdiff-ws-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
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
        let (_, cx) = cx.add_window_view(move |window, cx| {
            let ws = cx.new(|cx| Workspace::new(Request::Trees(spec), None, Args::default(), window, cx));
            *s2.borrow_mut() = Some(ws.clone());
            Root::new(ws, window, cx)
        });
        let ws: Entity<Workspace> = slot.borrow_mut().take().unwrap();
        let tree = cx.update(|_, cx| ws.read(cx).active_tree().unwrap());
        cx.update(|_, cx| tree.update(cx, |t, _| t.wait_for_scan()));
        cx.run_until_parked();
        (ws, cx, dir)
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
        let (ws, cx, dir) = tree_workspace(cx, "tabs", &files, false);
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
        // Closing the comparison closes the files kept from it; the last tab leaves a new
        // comparison, not a closed window.
        cx.update(|window, cx| ws.update(cx, |w, cx| w.close(1, window, cx)));
        assert_eq!(state(&ws, cx).0, vec!["New comparison".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn scroll_the_preview_from_the_navigator(cx: &mut TestAppContext) {
        let long: String = (0..200).map(|i| format!("line {i}\n")).collect();
        let files = [("x.txt", long.as_str(), "other\n")];
        let (ws, cx, dir) = tree_workspace(cx, "scroll", &files, true);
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
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn vim_ctrl_w_moves_between_list_and_comparison(cx: &mut TestAppContext) {
        let files = [("f.txt", "one\n", "two\n")];
        let (ws, cx, dir) = tree_workspace(cx, "ctrlw", &files, true);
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
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn goto_definition_in_another_file(cx: &mut TestAppContext) {
        let files = [
            ("src/main.rs", "fn main() {\n    parse_args(1);\n}\n", "fn main() {\n    parse_args(2);\n}\n"),
            ("src/args.rs", "\npub fn parse_args(n: u32) {}\n", "\npub fn parse_args(n: u32) {}\n"),
        ];
        let (ws, cx, dir) = tree_workspace(cx, "gd", &files, true);
        let open_file = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|_, cx| ws.read(cx).active_location(cx))
        };
        // The changed main.rs is previewed; into the comparison, on the call (line 2), gd.
        cx.simulate_keystrokes("ctrl-w l");
        assert_eq!(open_file(cx).map(|l| l.0), Some("src/main.rs".into()));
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
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn dialog_open(cx: &mut VisualTestContext) -> bool {
        cx.run_until_parked();
        cx.update(|window, cx| window.has_active_dialog(cx))
    }

    #[gpui::test]
    fn escape_closes_dialogs(cx: &mut TestAppContext) {
        let files = [("x.txt", "one\n", "two\n")];
        let (_ws, cx, dir) = tree_workspace(cx, "esc", &files, false);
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
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn menu_mnemonics(cx: &mut TestAppContext) {
        let files = [("x.txt", "one\n", "two\n")];
        let (ws, cx, dir) = tree_workspace(cx, "menu", &files, false);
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
        cx.simulate_keystrokes("alt-h");
        assert_eq!(open(cx), Some(4), "Alt+H opens Help");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn vim_command_line_and_ctrl_w(cx: &mut TestAppContext) {
        let long: String = (1..=50).map(|i| format!("line {i}\n")).collect();
        let files = [("x.txt", long.as_str(), "changed\n"), ("y.txt", "1\n", "2\n")];
        let (ws, cx, dir) = tree_workspace(cx, "cmd", &files, true);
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
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn goto_definition_in_a_new_tab(cx: &mut TestAppContext) {
        let files = [
            ("src/main.rs", "fn main() {\n    parse_args(1);\n}\n", "fn main() {\n    parse_args(2);\n}\n"),
            ("src/args.rs", "\npub fn parse_args(n: u32) {}\n", "\npub fn parse_args(n: u32) {}\n"),
        ];
        let (ws, cx, dir) = tree_workspace(cx, "gD", &files, true);
        cx.simulate_keystrokes("ctrl-w l ^ g D");
        let (titles, active, _) = state(&ws, cx);
        assert_eq!(titles, vec!["test".to_string(), "args.rs".into()]);
        assert_eq!(active, 1);
        let loc = cx.update(|_, cx| ws.read(cx).active_location(cx));
        assert_eq!(loc, Some(("src/args.rs".into(), Some((1, 1)))));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
