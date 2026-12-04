//! The overview of a comparison (Review › Overview, `:overview`): size and reading time, the
//! groups with their coverage and risk, the changed symbols, the noise that was set aside and
//! the findings. Shown in the comparison's own tab; every row opens what it names.

use std::collections::BTreeMap;

use fastdiff_review::{Analysis, Noise, Severity, Side};
use gpui::{
    App, Context, Entity, FocusHandle, Focusable, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, WeakEntity, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme as _, Sizable as _, h_flex,
    button::{Button, ButtonVariants as _},
    v_flex,
};

fn singular(many: &str) -> &str {
    match many {
        "generated files" => "generated file",
        "format-only units" => "format-only unit",
        "comment-only units" => "comment-only unit",
        "moved blocks" => "moved block",
        "pure renames" => "pure rename",
        "repeats of a systematic edit" => "repeat of a systematic edit",
        "deleted files" => "deleted file",
        "deleted items" => "deleted item",
        other => other,
    }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    if n == 1 { format!("1 {one}") } else { format!("{n} {many}") }
}

use super::Workspace;
use super::buffer::Source;
use super::review::Review;

pub struct OverviewView {
    review: Entity<Review>,
    workspace: WeakEntity<Workspace>,
    focus: FocusHandle,
    /// The agents' reading guides, read when the overview opens.
    guides: Vec<(String, fastdiff_review::guide::Guide)>,
    _sub: gpui::Subscription,
}

impl OverviewView {
    pub fn new(review: Entity<Review>, workspace: WeakEntity<Workspace>, cx: &mut Context<Self>) -> Self {
        let sub = cx.observe(&review, |_, _, cx| cx.notify());
        let guides = review.read(cx).guides(cx);
        Self { review, workspace, focus: cx.focus_handle(), guides, _sub: sub }
    }
}

impl Focusable for OverviewView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// Minutes to read `cost` at `rate` cost units a second.
fn minutes(cost: f32, rate: f32) -> f32 {
    cost / rate.max(0.01) / 60.0
}

/// What a unit did to the symbols it defines: added, removed or changed.
fn symbol_rows(a: &Analysis) -> Vec<(String, String, String)> {
    let mut out: BTreeMap<(String, String), String> = BTreeMap::new();
    for f in &a.files {
        if f.generated {
            continue;
        }
        for u in &f.units {
            let what = match (u.old.is_empty(), u.new.is_empty()) {
                (true, false) => "added",
                (false, true) => "removed",
                _ => "changed",
            };
            for d in &u.defines {
                let e = out.entry((d.clone(), f.path.clone())).or_insert_with(|| what.to_string());
                if e != what {
                    *e = "changed".into();
                }
            }
        }
    }
    out.into_iter().map(|((name, path), what)| (what, name, path)).collect()
}

impl Render for OverviewView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let muted = theme.muted_foreground;
        let r = self.review.read(cx);
        let label = r.label.clone();
        let Some(a) = r.analysis.clone() else {
            return div()
                .track_focus(&self.focus)
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_color(muted)
                .child("Analyzing the comparison…")
                .into_any_element();
        };
        let mode = r.mode();
        let rate = r.speed.rate();
        let files = a.files.iter().filter(|f| !f.generated).count();
        let units: usize = a.files.iter().filter(|f| !f.generated).map(|f| f.units.len()).sum();
        let lines: usize = a.files.iter().filter(|f| !f.generated).map(|f| f.lines.len()).sum();
        let cost = a.cost();
        let left: f32 = a.files.iter().filter(|f| !f.generated).flat_map(|f| &f.lines).map(|l| l.cost - r.line_read(l.hash, l.cost)).sum();
        let ws = self.workspace.clone();
        let open = move |src: Source| {
            let ws = ws.clone();
            move |_: &gpui::ClickEvent, window: &mut Window, cx: &mut App| {
                let _ = ws.update(cx, |w, cx| w.open_buffer(src.clone(), window, cx));
            }
        };
        let heading = |t: &str| div().mt_3().mb_1().font_weight(gpui::FontWeight::SEMIBOLD).child(t.to_string());
        let row = |id: SharedString| {
            h_flex().id(id).gap_3().px_2().py(px(2.0)).rounded_sm().cursor_pointer().hover(|s| s.bg(theme.list_hover)).text_sm()
        };

        // Size and reading time.
        let mut size = format!("{files} files · {units} units · {lines} changed lines · about {:.0} min to read", minutes(cost, rate).ceil());
        if mode {
            size.push_str(&format!(" · {:.0} min left", minutes(left.max(0.0), rate).ceil()));
        }
        let advice = (lines > 400).then_some({
            "That is more than one sitting: reviews find fewer problems after 200 to 400 lines or an hour. Read it group by group; the Unread buffer picks up where you stopped."
        });

        // Groups.
        let ws3 = self.workspace.clone();
        let risk = fastdiff_review::order::risk(&a, &|_| 0);
        let groups = a.groups.iter().enumerate().map(|(gi, g)| {
            let (mut read, mut total, mut n) = (0.0f32, 0.0f32, 0usize);
            let mut rk = 0.0f32;
            for &(f, u) in &g.units {
                let fr = &a.files[f as usize];
                let unit = &fr.units[u as usize];
                for &i in &unit.lines {
                    let l = &fr.lines[i as usize];
                    total += l.cost;
                    read += r.line_read(l.hash, l.cost);
                    n += 1;
                }
                rk = rk.max(risk[f as usize][u as usize]);
            }
            let cov = if mode && total > 0.0 { format!("{:.0} %", (read / total * 100.0).floor()) } else { String::new() };
            let title = if g.noise { format!("{} (set aside)", g.title) } else { g.title.clone() };
            row(format!("group-{gi}").into())
                .child(div().flex_1().min_w_0().truncate().child(title))
                .child(div().w(px(90.0)).text_color(muted).child(plural(g.units.len(), "unit", "units")))
                .child(div().w(px(90.0)).text_color(muted).child(plural(n, "line", "lines")))
                .child(div().w(px(60.0)).child(cov))
                .child(
                    div()
                        .w(px(100.0))
                        .text_color(if rk >= 8.0 { theme.red } else if rk >= 4.0 { theme.yellow } else { muted })
                        .child(if g.noise { "" } else if rk >= 8.0 { "high risk" } else if rk >= 4.0 { "medium risk" } else { "low risk" }),
                )
                .on_click(open(Source::Group(gi)))
                .child({
                    let ws = ws3.clone();
                    let paths: Vec<String> = {
                        let mut p: Vec<String> = g.units.iter().map(|&(f, _)| a.files[f as usize].path.clone()).collect();
                        p.dedup();
                        p
                    };
                    Button::new(("group-filter", gi)).xsmall().ghost().label("Only these files").tooltip("Show only this group's files in the file list").on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        let paths = paths.clone();
                        let _ = ws.update(cx, |w, cx| {
                            if let Some(t) = w.active_tree() {
                                t.update(cx, |t, cx| t.set_only_why(Some(paths), "outside this group", cx));
                            }
                        });
                    })
                })
        });

        // Noise set aside.
        let mut noise: BTreeMap<&'static str, usize> = BTreeMap::new();
        for f in &a.files {
            if f.generated {
                *noise.entry("generated files").or_default() += 1;
                continue;
            }
            for u in &f.units {
                let k = match &u.noise {
                    Some(Noise::Format) => "format-only units",
                    Some(Noise::Comment) => "comment-only units",
                    Some(Noise::Moved { .. }) => "moved blocks",
                    Some(Noise::Rename { .. }) => "pure renames",
                    Some(Noise::Systematic { .. }) => "repeats of a systematic edit",
                    Some(Noise::DeletedFile) => "deleted files",
                    Some(Noise::DeletedItem) => "deleted items",
                    Some(Noise::Generated) | None => continue,
                };
                *noise.entry(k).or_default() += 1;
            }
        }
        let noise_text = if noise.is_empty() {
            "Nothing: every change counts in full.".to_string()
        } else {
            noise.iter().map(|(k, n)| if *n == 1 { format!("1 {}", singular(k)) } else { format!("{n} {k}") }).collect::<Vec<_>>().join(" · ")
        };

        // Findings, worst first.
        let mut findings: Vec<_> = a.findings.iter().collect();
        findings.sort_by_key(|f| std::cmp::Reverse(f.severity));
        let ws2 = self.workspace.clone();
        let finding_rows = findings.into_iter().enumerate().take(200).map(|(i, f)| {
            let path = a.files.get(f.file as usize).map(|x| x.path.clone()).unwrap_or_default();
            let color = match f.severity {
                Severity::High => theme.red,
                Severity::Medium => theme.yellow,
                Severity::Low => muted,
            };
            let (p2, line, pane) = (path.clone(), f.line, if f.side == Side::Old { 0 } else { 1 });
            let ws = ws2.clone();
            row(format!("finding-{i}").into())
                .child(div().w(px(150.0)).text_color(color).child(f.kind.replace('_', " ")))
                .child(div().w(px(260.0)).truncate().text_color(muted).child(format!("{path}:{}", f.line + 1)))
                .child(div().flex_1().min_w_0().truncate().child(f.message.clone()))
                .on_click(move |_, window, cx| {
                    let _ = ws.update(cx, |w, cx| w.reveal_in_comparison(p2.clone(), pane, line, window, cx));
                })
        });

        // Changed symbols.
        let symbols = symbol_rows(&a);
        let symbol_rows = symbols.into_iter().enumerate().take(300).map(|(i, (what, name, path))| {
            let color = match what.as_str() {
                "added" => theme.green,
                "removed" => theme.red,
                _ => theme.blue,
            };
            row(format!("sym-{i}").into())
                .child(div().w(px(80.0)).text_color(color).child(what))
                .child(div().w(px(260.0)).truncate().child(name.clone()))
                .child(div().flex_1().min_w_0().truncate().text_color(muted).child(path))
                .on_click(open(Source::Symbol(name)))
        });

        // The agents' guides: what the change is for, its chapters, what the guide leaves out.
        let mut guide_els: Vec<gpui::AnyElement> = Vec::new();
        for (gi, (author, g)) in self.guides.iter().enumerate() {
            guide_els.push(heading(&format!("Guide by {author}")).into_any_element());
            if !g.intent.is_empty() {
                guide_els.push(div().text_sm().child(g.intent.clone()).into_any_element());
            }
            for (ci, ch) in g.chapters.iter().enumerate() {
                let place = ch.places.first().cloned();
                let ws = self.workspace.clone();
                guide_els.push(
                    row(format!("guide-{gi}-{ci}").into())
                        .child(div().w(px(24.0)).text_color(muted).child(format!("{}.", ci + 1)))
                        .child(div().w(px(260.0)).truncate().child(ch.title.clone()))
                        .child(div().flex_1().min_w_0().truncate().text_color(muted).child(ch.why.clone()))
                        .child(div().text_xs().text_color(muted).child(format!("{} places", ch.places.len())))
                        .on_click(move |_, window, cx| {
                            let Some(p) = &place else { return };
                            let pane = if p.side == fastdiff_review::Side::Old { 0 } else { 1 };
                            let (file, line) = (p.file.clone(), p.line.unwrap_or(1).saturating_sub(1));
                            let _ = ws.update(cx, |w, cx| w.reveal_in_comparison(file, pane, line, window, cx));
                        })
                        .into_any_element(),
                );
            }
            let unexplained = g.unexplained(&a).len();
            let missing = g.missing(&a);
            let mut notes = Vec::new();
            if unexplained > 0 {
                notes.push(format!("{unexplained} changed units are in no chapter: read them yourself."));
            }
            if !missing.is_empty() {
                notes.push(format!("Expected but not found in the change: {}.", missing.join(", ")));
            }
            if !notes.is_empty() {
                guide_els.push(div().text_sm().text_color(theme.warning).child(notes.join(" ")).into_any_element());
            }
        }

        v_flex()
            .id("overview")
            .track_focus(&self.focus)
            .size_full()
            .overflow_y_scroll()
            .p_4()
            .gap_1()
            .child(div().text_xl().font_weight(gpui::FontWeight::SEMIBOLD).child(format!("Overview · {label}")))
            .child(div().text_sm().child(size))
            .when_some(advice, |el, t| el.child(div().text_sm().text_color(muted).child(t)))
            .child(
                h_flex()
                    .gap_2()
                    .mt_2()
                    .child(Button::new("open-unread").small().outline().label("Read Unread").on_click(open(Source::Unread)))
                    .child(Button::new("open-findings").small().outline().label("Findings").on_click(open(Source::Findings)))
                    .child(Button::new("open-flagged").small().outline().label("Flagged").on_click(open(Source::Flagged)))
                    .child(Button::new("open-pins").small().outline().label("Pinboard").on_click(open(Source::Pinboard))),
            )
            .children(guide_els)
            .child(heading("Groups").child(div().text_xs().text_color(muted).font_weight(gpui::FontWeight::NORMAL).child("Code that defines and uses the same names, best read together. Risk comes from findings, how many places use the code and its size. Click a group to read it as one buffer.")))
            .children(groups)
            .child(heading("Set aside"))
            .child(div().text_sm().text_color(muted).child(noise_text))
            .child(heading(&format!("Findings ({})", a.findings.len())))
            .when(a.findings.is_empty(), |el| el.child(div().text_sm().text_color(muted).child("None.")))
            .children(finding_rows)
            .child(heading("Changed symbols"))
            .children(symbol_rows)
            .into_any_element()
    }
}
