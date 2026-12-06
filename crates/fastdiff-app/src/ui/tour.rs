//! Tours: an agent (or anyone) gives the annotations of a topic a step order, and a small card
//! flies in on the right to walk the user through them, one note at a time. Optional: without
//! steps, annotations are plain notes.

use std::path::{Path, PathBuf};
use std::time::Duration;

use fastdiff_annotations::{Annotation, Filter};
use gpui::{
    Animation, AnimationExt as _, App, AppContext as _, Context, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, Task,
    WeakEntity, Window, div, ease_out_quint, prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme as _, Disableable as _, IndexPath, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    list::{List, ListDelegate, ListItem, ListState},
    v_flex,
};

use super::Workspace;
use super::annotations;
use super::cards::{self, CardDrag};
use crate::config::CardPos;

pub struct Tour {
    pub topic: String,
    /// The project the tour is in (see `annotations::project_root`).
    pub root: Option<PathBuf>,
    pub steps: Vec<Annotation>,
    pub index: usize,
    /// Bumped when a tour starts, so the card flies in again.
    pub run: u64,
    /// The MCP client that started it (None: the user): its steps go only to tabs that client
    /// may use.
    pub owner: Option<String>,
}

impl Tour {
    pub fn current(&self) -> Option<&Annotation> {
        self.steps.get(self.index)
    }
}

/// The notes of `topic` in project `root` (None: all projects) that have a step, in tour order.
pub fn steps(topic: &str, root: Option<&Path>, cx: &App) -> Vec<Annotation> {
    let Some(store) = annotations::store(cx) else { return Vec::new() };
    let mut v: Vec<Annotation> = store
        .list(&Filter {
            topic: Some(topic.to_string()),
            under: root.map(Path::to_path_buf),
            include_resolved: true,
            ..Default::default()
        })
        .unwrap_or_default()
        .into_iter()
        .filter(|a| a.step.is_some())
        .collect();
    v.sort_by_key(|a| (a.step, a.id));
    v
}

pub struct TourInfo {
    pub topic: String,
    pub root: PathBuf,
    pub steps: usize,
    pub author: String,
    pub first: String,
}

/// Every tour (topic and project) with steps, newest first.
pub fn all(cx: &App) -> Vec<TourInfo> {
    let Some(store) = annotations::store(cx) else { return Vec::new() };
    let mut notes: Vec<Annotation> = store
        .list(&Filter { include_resolved: true, ..Default::default() })
        .unwrap_or_default()
        .into_iter()
        .filter(|a| a.step.is_some() && a.topic.is_some())
        .collect();
    notes.sort_by_key(|a| (std::cmp::Reverse(a.updated), a.step));
    let mut out: Vec<TourInfo> = Vec::new();
    let mut roots: std::collections::HashMap<PathBuf, PathBuf> = Default::default();
    for a in &notes {
        let topic = a.topic.clone().unwrap_or_default();
        let dir = a.path.parent().unwrap_or(&a.path).to_path_buf();
        let root = roots.entry(dir.clone()).or_insert_with(|| annotations::project_root(&dir)).clone();
        match out.iter_mut().find(|t| t.topic == topic && t.root == root) {
            Some(t) => t.steps += 1,
            None => out.push(TourInfo { topic, root, steps: 1, author: a.author.clone(), first: String::new() }),
        }
    }
    for t in &mut out {
        t.first = steps(&t.topic, Some(&t.root), cx).first().map(|a| annotations::gist(&a.body)).unwrap_or_default();
    }
    out
}

/// The card on the right (or where the user dragged it by its header to): where we are, the
/// note, back and next.
pub fn render(tour: &Tour, loading: bool, pos: CardPos, ws: WeakEntity<Workspace>, cx: &mut Context<Workspace>) -> impl IntoElement + use<> {
    let theme = cx.theme().clone();
    let n = tour.steps.len();
    let i = tour.index;
    let a = tour.current().cloned();
    let (w1, w2, w3) = (ws.clone(), ws.clone(), ws);
    let dots = (0..n).map(|k| {
        div()
            .size(px(6.0))
            .rounded_full()
            .bg(if k == i { theme.primary } else if k < i { theme.muted_foreground.opacity(0.6) } else { theme.border })
    });
    let body = a.as_ref().map(|a| {
        let place = format!(
            "{}:{}{}",
            a.path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default(),
            a.line,
            if a.end_line > a.line { format!("–{}", a.end_line) } else { String::new() }
        );
        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .text_xs()
                    .child(div().text_color(annotations::kind_color(a.kind, cx)).child(a.kind.to_string()))
                    .child(div().text_color(theme.muted_foreground).truncate().child(place)),
            )
            .child(div().id("tour-body").max_h(px(320.0)).overflow_y_scroll().text_sm().child(a.body.clone()))
    });
    v_flex()
        .id("tour-card")
        .debug_selector(|| "tour-card".into())
        .absolute()
        .top(px(pos.top))
        .right(px(pos.right))
        .w(px(cards::TOUR_WIDTH))
        .p_3()
        .gap_3()
        .bg(theme.popover)
        .text_color(theme.popover_foreground)
        .border_1()
        .border_color(theme.border)
        .rounded(theme.radius_lg)
        .shadow_lg()
        .occlude()
        .child(
            // The header's text is the handle: drag it to move the card, double click to put it
            // back. The close button is beside it, so a click on it never starts a drag.
            h_flex()
                .gap_2()
                .child(
                    v_flex()
                        .id("tour-header")
                        .debug_selector(|| "tour-header".into())
                        .flex_1()
                        .min_w_0()
                        .cursor_grab()
                        .on_mouse_down(gpui::MouseButton::Left, cx.listener(|this, ev: &gpui::MouseDownEvent, _, cx| this.grab_card(ev, cx)))
                        .on_drag(CardDrag, |_, _, _, cx| cx.new(|_| CardDrag))
                        .child(div().text_xs().text_color(theme.muted_foreground).child(format!("Tour · step {} of {n}", i + 1)))
                        .child(div().font_weight(gpui::FontWeight::SEMIBOLD).truncate().child(tour.topic.clone())),
                )
                .child(
                    Button::new("tour-close").debug_selector(|| "tour-close".into()).label("×").ghost().small().tooltip("Close the tour (Esc)").on_click(move |_, _, cx| {
                        let _ = w1.update(cx, |w, cx| w.close_tour(cx));
                    }),
                ),
        )
        .when(loading, |el| {
            el.child(
                h_flex()
                    .id("tour-loading")
                    .gap_2()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(gpui_component::spinner::Spinner::new().xsmall())
                    .child("Loading the comparison; the view moves to this step when it is ready."),
            )
        })
        .children(body)
        .child(
            h_flex()
                .gap_2()
                .child(h_flex().flex_1().gap_1().flex_wrap().children(dots))
                .child(
                    Button::new("tour-prev")
                        .label("Back")
                        .small()
                        .disabled(i == 0)
                        .tooltip("Previous step (Alt+,)")
                        .on_click(move |_, window, cx| {
                            let _ = w2.update(cx, |w, cx| w.tour_step(-1, window, cx));
                        }),
                )
                .child(
                    Button::new("tour-next")
                        .debug_selector(|| "tour-next".into())
                        .label(if i + 1 >= n { "Done" } else { "Next" })
                        .small()
                        .primary()
                        .tooltip("Next step (Alt+.)")
                        .on_click(move |_, window, cx| {
                            let _ = w3.update(cx, |w, cx| {
                                if w.active_tour().is_some_and(|t| t.index + 1 >= t.steps.len()) {
                                    w.close_tour(cx);
                                } else {
                                    w.tour_step(1, window, cx);
                                }
                            });
                        }),
                ),
        )
        .with_animation(
            ("tour-fly-in", tour.run as usize),
            Animation::new(Duration::from_millis(260)).with_easing(ease_out_quint()),
            move |el, delta| el.right(px(pos.right - (pos.right + cards::TOUR_WIDTH) * (1.0 - delta))).opacity(delta),
        )
}

// --- Tours… (pick one) -----------------------------------------------------------------------

pub struct ToursDelegate {
    workspace: WeakEntity<Workspace>,
    all: Vec<TourInfo>,
    shown: Vec<usize>,
    selected: Option<usize>,
}

impl ListDelegate for ToursDelegate {
    type Item = ListItem;

    fn perform_search(&mut self, query: &str, _: &mut Window, cx: &mut Context<ListState<Self>>) -> Task<()> {
        let q = query.to_lowercase();
        self.shown = (0..self.all.len())
            .filter(|&i| {
                let t = &self.all[i];
                format!("{} {} {} {}", t.topic, t.root.display(), t.author, t.first).to_lowercase().contains(&q)
            })
            .collect();
        self.selected = (!self.shown.is_empty()).then_some(0);
        cx.notify();
        Task::ready(())
    }

    fn items_count(&self, _: usize, _: &App) -> usize {
        self.shown.len()
    }

    fn render_item(&mut self, ix: IndexPath, _: &mut Window, cx: &mut Context<ListState<Self>>) -> Option<ListItem> {
        let t = self.all.get(*self.shown.get(ix.row)?)?;
        let theme = cx.theme();
        Some(
            ListItem::new(ix.row).selected(self.selected == Some(ix.row)).child(
                v_flex()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .gap_2()
                            .text_sm()
                            .child(div().child(t.topic.clone()))
                            .child(div().text_color(theme.muted_foreground).child(format!(
                                "{} · {} steps · {}",
                                t.root.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default(),
                                t.steps,
                                t.author
                            ))),
                    )
                    .when(!t.first.is_empty(), |el| {
                        el.child(div().text_xs().text_color(theme.muted_foreground).truncate().child(t.first.clone()))
                    }),
            ),
        )
    }

    fn set_selected_index(&mut self, ix: Option<IndexPath>, _: &mut Window, cx: &mut Context<ListState<Self>>) {
        self.selected = ix.map(|i| i.row);
        cx.notify();
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<ListState<Self>>) {
        let Some(t) = self.selected.and_then(|s| self.shown.get(s)).and_then(|&i| self.all.get(i)) else { return };
        let (topic, root) = (t.topic.clone(), t.root.clone());
        window.close_dialog(cx);
        let _ = self.workspace.update(cx, |w, cx| w.start_tour(&topic, Some(root), None, window, cx));
    }

    fn cancel(&mut self, window: &mut Window, cx: &mut Context<ListState<Self>>) {
        window.close_dialog(cx);
    }
}

pub fn open_list(workspace: WeakEntity<Workspace>, window: &mut Window, cx: &mut App) {
    let all = all(cx);
    if all.is_empty() {
        window.push_notification("No tours yet. Agents make them with add_annotations and tour: true.", cx);
        return;
    }
    let delegate = ToursDelegate { workspace, shown: (0..all.len()).collect(), all, selected: Some(0) };
    let list = cx.new(|cx| ListState::new(delegate, window, cx).searchable(true));
    let focus = list.clone();
    window.open_dialog(cx, move |dialog, _, _| {
        dialog.title("Tours").w(px(640.0)).child(div().h(px(320.0)).child(List::new(&list).search_placeholder("Filter tours…")))
    });
    focus.update(cx, |l, cx| l.focus(window, cx));
}
