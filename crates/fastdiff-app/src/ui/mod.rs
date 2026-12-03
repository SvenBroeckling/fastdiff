//! GPUI front end.

mod actions;
mod bookmarks;
mod colors;
mod definitions;
mod file_view;
mod goto_file;
mod menus;
mod search;
mod settings_dialog;
mod start;
pub mod state;
pub(crate) mod syntax;
mod tree_view;

use std::path::PathBuf;

use gpui::{
    AnyElement, App, AppContext as _, Context, DispatchPhase, Entity, Focusable,
    InteractiveElement as _, IntoElement, ParentElement as _, PathPromptOptions, Render,
    ScrollDelta, ScrollEvent, SharedString, StatefulInteractiveElement as _, Styled as _,
    Window, WindowBackgroundAppearance, WindowBounds, WindowOptions, canvas, div,
    prelude::FluentBuilder as _, px, size,
};
use gpui_component::{
    ActiveTheme as _, IconName, Root, Sizable as _, TitleBar, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    menu::AppMenuBar,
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

    fn element(&self) -> AnyElement {
        match self {
            TabView::Start(v) => v.clone().into_any_element(),
            TabView::File(v) => v.clone().into_any_element(),
            TabView::Tree(v) => v.clone().into_any_element(),
        }
    }
}

struct Tab {
    title: SharedString,
    view: TabView,
    origin: Option<Origin>,
}

pub struct Workspace {
    tabs: Vec<Tab>,
    active: usize,
    args: Args,
    menu_bar: Entity<AppMenuBar>,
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
        let menu_bar = AppMenuBar::new(cx);
        let s = state::settings(cx);
        let menu_key = (state::lists_version(cx), s.theme_mode, s.blur, s.wrap_lines, s.vim_mode);
        let mut this = Self {
            tabs: Vec::new(),
            active: 0,
            args,
            menu_bar,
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
                Tab { title: "New comparison".into(), view: TabView::Start(view), origin: None }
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
                Tab { title: title.into(), view: TabView::File(view), origin: origin.clone() }
            }
            Request::Trees(spec) => {
                let quick = self.args.quick;
                let key = origin.clone();
                let view = cx.new(|cx| TreeView::new(spec, key, quick, file_opts, window, cx));
                let sub = cx.subscribe_in(&view, window, |this, _, ev: &TreeEvent, window, cx| {
                    let TreeEvent::OpenInTab { files, labels, origin, path } = ev;
                    this.open_file_tab(files.clone(), labels.clone(), origin.clone(), path.clone(), window, cx);
                });
                self._subs.push(sub);
                let title = view.read(cx).title();
                Tab { title: title.into(), view: TabView::Tree(view), origin: origin.clone() }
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

    /// A file of a folder or git comparison in a tab of its own, opened in the background
    /// (middle click, like a browser).
    fn open_file_tab(
        &mut self,
        files: Vec<FileSpec>,
        labels: Vec<String>,
        origin: Option<Origin>,
        path: String,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let file_opts = self.file_options(cx);
        let title = path.rsplit('/').next().unwrap_or(&path).to_string();
        let view = cx.new(|cx| {
            let mut v = FileDiffView::new(files, labels, file_opts, cx);
            v.set_bookmark_key(origin, Some(path));
            v
        });
        // No origin: the tab is not a stored comparison of its own (recent list, dedup).
        self.tabs.insert(self.active + 1, Tab { title: title.into(), view: TabView::File(view), origin: None });
        cx.notify();
    }

    /// Alt+1: from the comparison to the file list and back.
    fn focus_navigation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(Tab { view: TabView::Tree(t), .. }) = self.tabs.get(self.active) {
            let (list, comparison) = t.read(cx).focus_handles(cx);
            match comparison {
                Some(c) if list.is_focused(window) => window.focus(&c, cx),
                _ => window.focus(&list, cx),
            }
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

    fn activate(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix < self.tabs.len() {
            self.active = ix;
            self.tabs[ix].view.focus(window, cx);
            window.set_window_title(&format!("{} — fastdiff", self.tabs[ix].title));
            cx.notify();
        }
    }

    fn close(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix >= self.tabs.len() {
            return;
        }
        self.tabs.remove(ix);
        if self.tabs.is_empty() {
            window.remove_window();
            return;
        }
        self.active = self.active.min(self.tabs.len() - 1);
        self.activate(self.active, window, cx);
    }

    fn step_file(&mut self, forward: bool, cx: &mut Context<Self>) {
        if let Some(Tab { view: TabView::Tree(tree), .. }) = self.tabs.get(self.active) {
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
        match self.tabs.get(self.active).map(|t| &t.view) {
            Some(TabView::Tree(t)) => goto_file::open(t.clone(), window, cx),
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
        h_flex()
            .h(gpui::rems(2.1))
            .bg(theme.tab_bar)
            .border_b_1()
            .border_color(theme.border)
            .children(self.tabs.iter().enumerate().map(|(i, tab)| {
                let active = i == self.active;
                h_flex()
                    .id(("tab", i))
                    .h_full()
                    .pl_3()
                    .pr_1()
                    .gap_2()
                    .max_w(px(420.0))
                    .text_sm()
                    .border_r_1()
                    .border_color(theme.border)
                    .when(active, |el| {
                        el.bg(theme.tab_active).text_color(theme.tab_active_foreground).border_b_2().border_color(theme.primary)
                    })
                    .when(!active, |el| el.text_color(theme.tab_foreground).hover(|s| s.bg(theme.list_hover)))
                    .on_click(cx.listener(move |this, _, window, cx| this.activate(i, window, cx)))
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

fn show_shortcuts(window: &mut Window, cx: &mut App) {
    window.open_dialog(cx, |dialog, _, cx| {
        let theme = cx.theme();
        dialog.title("Keyboard Shortcuts").w(px(640.0)).child(
            v_flex().gap_1().children(SHORTCUTS.iter().map(|(keys, what)| {
                h_flex()
                    .gap_4()
                    .text_sm()
                    .child(div().w(px(300.0)).flex_none().font_family(theme.mono_font_family.clone()).child(*keys))
                    .child(div().text_color(theme.muted_foreground).child(*what))
            })),
        )
    });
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
        let content = self.tabs.get(self.active).map(|t| t.view.element());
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
            .on_action(cx.listener(|_, _: &ShowShortcuts, window, cx| show_shortcuts(window, cx)))
            .on_action(cx.listener(|_, _: &About, window, cx| show_about(window, cx)))
            .child(self.render_title_bar(cx))
            .when(self.tabs.len() > 1, |el| el.child(self.render_tabs(cx)))
            .child(div().flex_1().min_h_0().children(content))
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
        gpui::BorrowAppContext::update_global::<state::AppState, _>(cx, |s, _| settings(&mut s.settings));
    });
}
