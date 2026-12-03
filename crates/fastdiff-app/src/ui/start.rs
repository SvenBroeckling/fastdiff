//! Start page: pick files, directories or git revisions to compare.

use std::path::PathBuf;

use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, ParentElement as _, PathPromptOptions, Render,
    SharedString, Styled as _, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme as _, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    v_flex,
};

use crate::cli::{Args, origin, resolve};
use crate::config::Origin;
use crate::input::Request;

pub enum StartEvent {
    Open(Origin),
}

impl EventEmitter<StartEvent> for StartView {}

pub struct StartView {
    inputs: Vec<Entity<InputState>>,
    error: Option<SharedString>,
    focus: FocusHandle,
    _subs: Vec<gpui::Subscription>,
}

impl Focusable for StartView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl StartView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let placeholders = [
            "Left: file, directory or git revision (e.g. main)",
            "Right: file, directory or git revision (empty = working tree)",
            "Optional third pane (3-way; the middle pane is the base)",
        ];
        let inputs: Vec<_> = placeholders
            .iter()
            .map(|p| cx.new(|cx| InputState::new(window, cx).placeholder(*p)))
            .collect();
        let subs = inputs
            .iter()
            .map(|i| {
                cx.subscribe_in(i, window, |this, _, ev: &InputEvent, _, cx| {
                    if let InputEvent::PressEnter { .. } = ev {
                        this.compare(cx);
                    }
                })
            })
            .collect();
        Self { inputs, error: None, focus: cx.focus_handle(), _subs: subs }
    }

    /// Fill the inputs with `paths` (e.g. picked in a file dialog) and focus the next empty one.
    pub fn prefill(&mut self, paths: &[String], window: &mut Window, cx: &mut Context<Self>) {
        for (input, p) in self.inputs.iter().zip(paths) {
            input.update(cx, |s, cx| s.set_value(p.clone(), window, cx));
        }
        if let Some(next) = self.inputs.get(paths.len()) {
            next.update(cx, |s, cx| s.focus(window, cx));
        }
    }

    fn values(&self, cx: &App) -> Vec<String> {
        self.inputs
            .iter()
            .map(|i| i.read(cx).value().trim().to_string())
            .collect()
    }

    fn compare(&mut self, cx: &mut Context<Self>) {
        let vals = self.values(cx);
        let mut paths: Vec<String> = vals.into_iter().filter(|v| !v.is_empty()).collect();
        // A single revision → compare with the working tree.
        if paths.len() == 2 && !std::path::Path::new(&paths[0]).exists() && !std::path::Path::new(&paths[1]).exists() {
            paths = vec![format!("{}..{}", paths[0], paths[1])];
        }
        let args = Args { paths, ..Default::default() };
        match resolve(&args) {
            Ok(Request::Start) => self.error = Some("Enter something to compare".into()),
            Ok(_) => {
                self.error = None;
                cx.emit(StartEvent::Open(origin(&args)));
            }
            Err(e) => self.error = Some(format!("{e:#}").into()),
        }
        cx.notify();
    }

    fn browse(&mut self, ix: usize, dirs: bool, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: !dirs,
            directories: dirs,
            multiple: false,
            prompt: None,
        });
        let input = self.inputs[ix].clone();
        cx.spawn_in(window, async move |_, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(p) = paths.into_iter().next() {
                    let p: PathBuf = p;
                    let _ = input.update_in(cx, |s, window, cx| {
                        s.set_value(p.display().to_string(), window, cx);
                    });
                }
        })
        .detach();
    }
}

impl Render for StartView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let mut form = v_flex().gap_2().w(px(720.0));
        for (i, input) in self.inputs.iter().enumerate() {
            form = form.child(
                h_flex()
                    .gap_1()
                    .child(div().flex_1().child(Input::new(input)))
                    .child(
                        Button::new(("file", i))
                            .icon(IconName::File)
                            .ghost()
                            .small()
                            .tooltip("Choose file")
                            .on_click(cx.listener(move |this, _, window, cx| this.browse(i, false, window, cx))),
                    )
                    .child(
                        Button::new(("dir", i))
                            .icon(IconName::Folder)
                            .ghost()
                            .small()
                            .tooltip("Choose directory")
                            .on_click(cx.listener(move |this, _, window, cx| this.browse(i, true, window, cx))),
                    ),
            );
        }
        v_flex()
            .id("start")
            .track_focus(&self.focus)
            .size_full()
            .items_center()
            .justify_center()
            .gap_4()
            .child(div().text_2xl().font_weight(gpui::FontWeight::SEMIBOLD).child("fastdiff"))
            .child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("Compare files, directories and git revisions"),
            )
            .child(form)
            .when_some(self.error.clone(), |el, e| el.child(div().text_color(theme.danger).child(e)))
            .child(
                Button::new("compare")
                    .label("Compare")
                    .primary()
                    .on_click(cx.listener(|this, _, _, cx| this.compare(cx))),
            )
            .child(
                v_flex()
                    .gap_1()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("Revisions: main · HEAD~3 · v1.0 · main..feature · main...feature")
                    .child("Command line: fastdiff A B [C] · fastdiff main..feature · fastdiff --cached"),
            )
    }
}
