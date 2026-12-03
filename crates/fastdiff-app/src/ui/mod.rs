//! GPUI front end.

mod actions;
mod colors;
mod file_view;
mod start;
mod syntax;
mod tree_view;

use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, Focusable, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, TitlebarOptions, Window, WindowBounds, WindowOptions, div,
    prelude::FluentBuilder as _, px, size,
};
use gpui_component::{
    ActiveTheme as _, IconName, Root, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};

use crate::cli::Args;
use crate::headless::diff_options;
use crate::input::Request;
use actions::*;
use file_view::FileDiffView;
use start::{StartEvent, StartView};
use tree_view::TreeView;

pub fn run(request: Request, args: Args) {
    let app = gpui_platform::application().with_assets(gpui_kit_assets::Assets);
    log::info!("starting application");
    app.run(move |cx: &mut App| {
        log::info!("application running");
        gpui_component::init(cx);
        actions::bind(cx);
        cx.on_action(|_: &Quit, cx| cx.quit());
        let bounds = WindowBounds::centered(None, size(px(1480.0), px(920.0)), cx);
        let options = WindowOptions {
            window_bounds: Some(bounds),
            titlebar: Some(TitlebarOptions {
                title: Some("fastdiff".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let window = cx.open_window(options, |window, cx| {
            let ws = cx.new(|cx| Workspace::new(request, args, window, cx));
            cx.new(|cx| Root::new(ws, window, cx))
        });
        log::info!("window opened: {}", window.is_ok());
        if let Err(e) = window {
            eprintln!("fastdiff: cannot open window: {e:#}");
            cx.quit();
            return;
        }
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        cx.activate(true);
    });
}

/// Follow the OS light/dark preference and use the system's UI and monospace fonts.
fn apply_system_look(window: &mut Window, cx: &mut App) {
    gpui_component::Theme::sync_system_appearance(Some(window), cx);
    let (ui, mono) = system_fonts();
    gpui_component::Theme::update(cx, |t| {
        t.font_family = ui.into();
        t.mono_font_family = mono.into();
    });
}

#[cfg(target_os = "windows")]
fn system_fonts() -> (String, String) {
    ("Segoe UI".into(), "Cascadia Mono".into())
}

#[cfg(not(target_os = "windows"))]
fn system_fonts() -> (String, String) {
    let fc = |pattern: &str, fallback: &str| {
        std::process::Command::new("fc-match")
            .args(["-f", "%{family[0]}", pattern])
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| fallback.to_string())
    };
    (fc("sans-serif", "Noto Sans"), fc("monospace", "DejaVu Sans Mono"))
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
}

pub struct Workspace {
    tabs: Vec<Tab>,
    active: usize,
    args: Args,
    _subs: Vec<gpui::Subscription>,
}

impl Workspace {
    fn new(request: Request, args: Args, window: &mut Window, cx: &mut Context<Self>) -> Self {
        apply_system_look(window, cx);
        let appearance_sub = cx.observe_window_appearance(window, |_, window, cx| {
            gpui_component::Theme::sync_system_appearance(Some(window), cx);
        });
        let activation_sub = cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                this.check_external_changes(cx);
            }
        });
        let mut this =
            Self { tabs: Vec::new(), active: 0, args, _subs: vec![appearance_sub, activation_sub] };
        this.open(request, window, cx);
        this
    }

    fn open(&mut self, request: Request, window: &mut Window, cx: &mut Context<Self>) {
        let file_opts = diff_options(&self.args);
        let tab = match request {
            Request::Start => {
                let view = cx.new(|cx| StartView::new(window, cx));
                let sub = cx.subscribe_in(&view, window, |this, _, ev: &StartEvent, window, cx| {
                    let StartEvent::Open(req) = ev;
                    this.open(req.clone(), window, cx);
                });
                self._subs.push(sub);
                Tab { title: "Start".into(), view: TabView::Start(view) }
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
                let view = cx.new(|cx| FileDiffView::new(files, labels, file_opts, cx));
                Tab { title: title.into(), view: TabView::File(view) }
            }
            Request::Trees(spec) => {
                let quick = self.args.quick;
                let view = cx.new(|cx| TreeView::new(spec, quick, file_opts, window, cx));
                let title = view.read(cx).title();
                Tab { title: title.into(), view: TabView::Tree(view) }
            }
        };
        // Replace a lone start tab instead of stacking.
        if self.tabs.len() == 1 && matches!(self.tabs[0].view, TabView::Start(_)) && !matches!(tab.view, TabView::Start(_)) {
            self.tabs.clear();
        }
        self.tabs.push(tab);
        self.active = self.tabs.len() - 1;
        self.tabs[self.active].view.focus(window, cx);
        window.set_window_title(&format!("{} — fastdiff", self.tabs[self.active].title));
        cx.notify();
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

    fn step_file(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(Tab { view: TabView::Tree(tree), .. }) = self.tabs.get(self.active) {
            tree.update(cx, |t, cx| t.step_file(forward, cx));
            let _ = window;
        }
    }

    /// Reload files of the active tab that changed on disk (on window activation).
    fn check_external_changes(&mut self, cx: &mut Context<Self>) {
        let file = match self.tabs.get(self.active).map(|t| &t.view) {
            Some(TabView::File(f)) => Some(f.clone()),
            Some(TabView::Tree(t)) => t.read(cx).file_view().cloned(),
            _ => None,
        };
        if let Some(f) = file {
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

    fn render_tabs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        h_flex()
            .h(px(32.0))
            .bg(theme.tab_bar)
            .border_b_1()
            .border_color(theme.border)
            .children(self.tabs.iter().enumerate().map(|(i, tab)| {
                let active = i == self.active;
                h_flex()
                    .id(("tab", i))
                    .h_full()
                    .px_3()
                    .gap_2()
                    .max_w(px(420.0))
                    .text_sm()
                    .border_r_1()
                    .border_color(theme.border)
                    .when(active, |el| el.bg(theme.tab_active).text_color(theme.tab_active_foreground))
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
                    .tooltip("New comparison")
                    .on_click(cx.listener(|this, _, window, cx| this.open(Request::Start, window, cx))),
            )
    }
}

impl Render for Workspace {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = self.tabs.get(self.active).map(|t| t.view.element());
        v_flex()
            .id("workspace")
            .key_context("Workspace")
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .on_action(cx.listener(|this, _: &NextFile, window, cx| this.step_file(true, window, cx)))
            .on_action(cx.listener(|this, _: &PrevFile, window, cx| this.step_file(false, window, cx)))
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
            .when(self.tabs.len() > 1, |el| el.child(self.render_tabs(cx)))
            .child(div().flex_1().min_h_0().children(content))
    }
}
