//! Review mode in the workspace: the actions of the Review menu, the coverage dialog that
//! also explains how coverage is measured, and the clock that drives reading credit.

use std::time::{Duration, Instant};

use fastdiff_review::tracker::Speed;
use gpui::{App, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _, StatefulInteractiveElement as _, Styled as _, Window, div, px};
use gpui_component::{
    ActiveTheme as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};

use super::Workspace;
use super::review::{Review, Share};
use super::state;

impl Workspace {
    /// The review of the active comparison (its file list's, or a file tab's).
    pub fn active_review(&self, cx: &App) -> Option<Entity<Review>> {
        if let Some(t) = self.active_tree() {
            return Some(t.read(cx).review.clone());
        }
        self.active_file_view(cx).and_then(|f| f.read(cx).review().cloned())
    }

    /// Start the reading clock: about five ticks a second, credit for the visible file view
    /// while the window is active and no dialog covers it.
    pub(super) fn start_review_clock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let task = cx.spawn_in(window, async move |this, cx| {
            let mut last = Instant::now();
            loop {
                cx.background_executor().timer(Duration::from_millis(200)).await;
                let dt = last.elapsed().as_secs_f32();
                last = Instant::now();
                let alive = this.update_in(cx, |w, window, cx| {
                    let mode = w.active_review(cx).is_some_and(|r| r.read(cx).mode());
                    if super::review::set_active_mode(mode, cx) {
                        w.sync_review_menu(cx);
                    }
                    if !mode {
                        return;
                    }
                    let attentive = window.is_window_active() && !window.has_active_dialog(cx);
                    if let Some(fv) = w.active_file_view(cx) {
                        fv.update(cx, |f, cx| f.review_tick(dt, attentive, cx));
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        self._subs.push(gpui::Subscription::new(move || drop(task)));
    }

    pub(super) fn sync_review_menu(&mut self, cx: &mut Context<Self>) {
        super::menus::install(cx);
        self.menu_bar.update(cx, |m, cx| m.reload(cx));
    }

    fn with_review(&mut self, window: &mut Window, cx: &mut Context<Self>, f: impl FnOnce(Entity<Review>, &mut Window, &mut Context<Self>)) {
        match self.active_review(cx) {
            Some(r) => f(r, window, cx),
            None => window.push_notification("Open a comparison first.", cx),
        }
    }

    /// Review mode on or off for the active comparison. The first time ever, the explanation
    /// opens.
    pub fn toggle_review_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let on = !self.active_review(cx).is_some_and(|r| r.read(cx).mode());
        self.set_review_mode(on, window, cx);
    }

    pub fn set_review_mode(&mut self, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.with_review(window, cx, |r, window, cx| {
            if r.read(cx).mode() == on {
                window.push_notification(if on { "Review mode is already on." } else { "Review mode is already off." }, cx);
                return;
            }
            r.update(cx, |r, cx| r.set_mode(on, cx));
            super::review::set_active_mode(on, cx);
            cx.notify();
            if on && !state::settings(cx).review_intro_seen {
                state::update_settings(cx, |s| s.review_intro_seen = true);
                open_coverage(r, window, cx);
            } else {
                window.push_notification(if on { "Review mode on: coverage is tracked for this comparison." } else { "Review mode off. Your review stays saved." }, cx);
            }
        });
    }

    /// Review › Report › Save Report… / Copy Report as Markdown: the same report as
    /// `fastdiff --review-report`, from the stored state (pending credit is written first).
    /// Review › Report › Save Report…: the options (remembered), then the file name.
    pub fn save_report_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_tree().is_none() {
            window.push_notification("The report covers folder and git comparisons.", cx);
            return;
        }
        let ws = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, cx| {
            use gpui_component::checkbox::Checkbox;
            let s = state::settings(cx);
            let ws = ws.clone();
            dialog
                .title("Save Review Report")
                .w(px(520.0))
                .child(
                    v_flex()
                        .gap_2()
                        .child(div().text_sm().text_color(cx.theme().muted_foreground).child(
                            "A Markdown report of the change: coverage, the guide, flags and notes, findings, what was not read, and a table per file. The same as fastdiff --review-report.",
                        ))
                        .child(Checkbox::new("rep-excerpts").label("Code excerpts under flags and notes").checked(s.report_excerpts).on_click(|v, _, cx| {
                            state::update_settings(cx, |s| s.report_excerpts = *v)
                        }))
                        .child(Checkbox::new("rep-agents").label("Agent notes").checked(!s.report_no_agent_notes).on_click(|v, _, cx| {
                            state::update_settings(cx, |s| s.report_no_agent_notes = !*v)
                        }))
                        .child(Checkbox::new("rep-open").label("Open items only").checked(s.report_open_only).on_click(|v, _, cx| {
                            state::update_settings(cx, |s| s.report_open_only = *v)
                        })),
                )
                .footer(h_flex().w_full().justify_end().gap_2().child(Button::new("rep-save").primary().label("Save…").on_click(move |_, window, cx| {
                    window.close_dialog(cx);
                    let _ = ws.update(cx, |w, cx| w.review_report(false, window, cx));
                })))
        });
    }

    pub fn review_report(&mut self, copy: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tree) = self.active_tree() else {
            window.push_notification("The report covers folder and git comparisons.", cx);
            return;
        };
        let Some(origin) = tree.read(cx).origin().cloned() else {
            window.push_notification("This comparison has no origin to report on.", cx);
            return;
        };
        let review = tree.read(cx).review.clone();
        review.update(cx, |r, cx| r.flush(cx));
        let store = super::annotations::store(cx);
        let cwd = origin.repo.clone().or_else(|| std::env::current_dir().ok()).unwrap_or_default();
        let args = crate::cli::Args { paths: origin.paths.clone(), cached: origin.cached, repo: origin.repo.clone(), ..Default::default() };
        let s = state::settings(cx);
        let report_opts = fastdiff_review::report::Options { excerpts: s.report_excerpts, agent_notes: !s.report_no_agent_notes, open_only: s.report_open_only };
        let task = gpui::AppContext::background_spawn(cx, async move {
            let cmp = crate::headless_review::Comparison::resolve(&args, &cwd, Default::default())?;
            let a = cmp.analyze();
            let opts = report_opts;
            anyhow::Ok((crate::headless_review::report_markdown(&cmp, &a, store.as_deref(), opts), cwd))
        });
        window.push_notification("Writing the review report…", cx);
        cx.spawn_in(window, async move |_, cx| {
            let (md, dir) = match task.await {
                Ok(r) => r,
                Err(e) => {
                    log::warn!("review report: {e:#}");
                    let _ = cx.update(|window, cx| window.push_notification(format!("Review report: {e:#}"), cx));
                    return;
                }
            };
            if copy {
                let _ = cx.update(|window, cx| {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(md));
                    window.push_notification("The review report is on the clipboard (Markdown).", cx);
                });
                return;
            }
            let Ok(rx) = cx.update(|_, cx| cx.prompt_for_new_path(&dir, Some("review.md"))) else { return };
            let Ok(Ok(Some(path))) = rx.await else { return };
            let msg = match std::fs::write(&path, md) {
                Ok(()) => format!("Saved the review report to {}.", path.display()),
                Err(e) => format!("Could not save {}: {e}", path.display()),
            };
            let _ = cx.update(|window, cx| window.push_notification(msg, cx));
        })
        .detach();
    }

    /// Review › Show › …: limit the file list to the files with unread lines, with flags, or
    /// changed since the last round. The same entry again shows all files.
    pub fn show_only(&mut self, what: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tree) = self.active_tree() else { return };
        let review = tree.read(cx).review.clone();
        let (why, empty) = match what {
            0 => ("(all their lines are read)", "Every changed line is read."),
            1 => ("(no flags)", "Nothing is flagged."),
            _ => ("(unchanged since the last round)", "Nothing changed since the last round, or no round is finished yet."),
        };
        if tree.read(cx).only_why() == Some(why) {
            tree.update(cx, |t, cx| t.set_only(None, cx));
            return;
        }
        let r = review.read(cx);
        let Some(a) = r.analysis.clone() else {
            review.update(cx, |r, cx| r.ensure_analysis(cx));
            window.push_notification("The comparison is still being analyzed; try again in a moment.", cx);
            return;
        };
        let paths: Vec<String> = match what {
            0 => a.files.iter().filter(|f| !f.generated && f.lines.iter().any(|l| r.line_read(l.hash, l.cost) < l.cost * 0.999)).map(|f| f.path.clone()).collect(),
            1 => {
                let mut p: Vec<String> = r.flags.iter().map(|f| f.path.clone()).collect();
                p.sort();
                p.dedup();
                p
            }
            _ => match &r.since {
                Some((_, seen)) => a.files.iter().filter(|f| f.lines.iter().any(|l| !seen.contains(&l.hash))).map(|f| f.path.clone()).collect(),
                None => Vec::new(),
            },
        };
        if paths.is_empty() {
            window.push_notification(empty, cx);
            return;
        }
        tree.update(cx, |t, cx| t.set_only_why(Some(paths), why, cx));
        self.sync_review_menu(cx);
    }

    /// Review › Navigate › Trail: where go to definition and the review lists led, to go back to
    /// any of it or keep it as a pinboard.
    pub fn show_trail(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tree) = self.active_tree() else {
            window.push_notification("The trail belongs to folder and git comparisons.", cx);
            return;
        };
        let trail = tree.read(cx).trail.clone();
        if trail.is_empty() {
            window.push_notification("The trail is empty: it grows as you follow definitions (F12) and open places from buffers.", cx);
            return;
        }
        let review = tree.read(cx).review.clone();
        let ws = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, cx| {
            let theme = cx.theme().clone();
            let rows = trail.iter().enumerate().map(|(i, (path, pane, line))| {
                let ws = ws.clone();
                let (p, pane, line) = (path.clone(), *pane, *line);
                Button::new(("trail", i))
                    .ghost()
                    .w_full()
                    .justify_start()
                    .label(format!("{}. {path}:{}{}", i + 1, line + 1, if pane == 0 { " (old)" } else { "" }))
                    .on_click(move |_, window, cx| {
                        window.close_dialog(cx);
                        let _ = ws.update(cx, |w, cx| w.reveal_in_comparison(p.clone(), pane, line, window, cx));
                    })
            });
            let (review, trail2) = (review.clone(), trail.clone());
            dialog
                .title("Trail")
                .w(px(720.0))
                .child(div().text_sm().text_color(theme.muted_foreground).child("The places go to definition and the buffers led to in this comparison, oldest first."))
                .child(v_flex().gap_1().children(rows))
                .footer(h_flex().w_full().justify_end().child(Button::new("trail-pin").label("Pin the Changed Places").on_click(move |_, window, cx| {
                    let mut n = 0;
                    review.update(cx, |r, cx| {
                        let pins = r.pins(cx);
                        let units: Vec<(String, u64)> = trail2
                            .iter()
                            .filter_map(|(path, pane, line)| {
                                let (_, fr) = r.file(path)?;
                                let side = if *pane == 0 { fastdiff_review::Side::Old } else { fastdiff_review::Side::New };
                                let u = fr.units.iter().find(|u| if side == fastdiff_review::Side::Old { u.old.contains(line) } else { u.new.contains(line) })?;
                                Some((path.clone(), u.hash))
                            })
                            .collect();
                        for (p, h) in units {
                            if !pins.contains(&(p.clone(), h)) && !r.pins(cx).contains(&(p.clone(), h)) {
                                r.toggle_pin(&p, h, cx);
                                n += 1;
                            }
                        }
                    });
                    window.close_dialog(cx);
                    window.push_notification(if n == 0 { "No changed places on the trail to pin (the comparison may still be analyzing).".to_string() } else { format!("Pinned {n} places (Review › Open Buffer › Pinboard).") }, cx);
                })))
        });
    }

    pub fn review_action(&mut self, what: ReviewAction, window: &mut Window, cx: &mut Context<Self>) {
        self.with_review(window, cx, |r, window, cx| {
            if !r.read(cx).mode() && !matches!(what, ReviewAction::Coverage | ReviewAction::Reset) {
                window.push_notification("Review mode is off for this comparison (Review › Review Mode, Ctrl+Shift+R).", cx);
                return;
            }
            match what {
                ReviewAction::Coverage => open_coverage(r, window, cx),
                ReviewAction::FinishRound => {
                    let round = r.update(cx, |r, cx| r.finish_round(cx));
                    let msg = match round {
                        Some(n) => format!("Round {n} finished. Lines that change from now on show as changed since this round."),
                        None => "Wait until the comparison is analyzed.".to_string(),
                    };
                    window.push_notification(msg, cx);
                }
                ReviewAction::MarkRestRead => {
                    r.update(cx, |r, cx| r.mark_rest_read(cx));
                    window.push_notification("The rest is marked as read.", cx);
                }
                ReviewAction::Clear => confirm_clear(r, window, cx),
                ReviewAction::Reset => confirm_reset(r, window, cx),
                ReviewAction::Discard => confirm_discard(r, window, cx),
                ReviewAction::Speed(s) => {
                    r.update(cx, |r, cx| r.set_speed(s, cx));
                    window.push_notification(format!("Reading speed: {}", s.label()), cx);
                }
            }
        });
    }
}

#[derive(Clone, Copy)]
pub enum ReviewAction {
    Coverage,
    FinishRound,
    MarkRestRead,
    Clear,
    Reset,
    Discard,
    Speed(Speed),
}

fn pct(s: Share) -> String {
    s.percent().map_or("–".into(), |p| format!("{p} %"))
}

/// The short status text: "Review · 61 % read" (None outside review mode).
pub fn status_text(review: &Entity<Review>, cx: &mut App) -> Option<String> {
    if !review.read(cx).mode() {
        return None;
    }
    if review.read(cx).analysis.is_none() {
        return Some("Review · analyzing…".into());
    }
    let total = review.update(cx, |r, _| r.total());
    let flags = review.read(cx).flags.len();
    let mut t = format!("Review · {} read", pct(total));
    if flags > 0 {
        t.push_str(&format!(" · {flags} flagged"));
    }
    Some(t)
}

pub fn confirm_clear(review: Entity<Review>, window: &mut Window, cx: &mut App) {
    let label = review.read(cx).label.clone();
    window.open_alert_dialog(cx, move |d, _, _| {
        let r = review.clone();
        d.confirm()
            .title("Clear coverage?")
            .description(format!(
                "Forgets what you have read and confirmed in {label}. Flags, rounds and notes stay. This cannot be undone."
            ))
            .on_ok(move |_, _, cx| {
                r.update(cx, |r, cx| r.clear_coverage(cx));
                true
            })
    });
}

/// Review › Stored Review › Reset Review Counters…: what everyone read, the confirmations and
/// the flags, after a dialog that lists what goes.
pub fn confirm_reset(review: Entity<Review>, window: &mut Window, cx: &mut App) {
    let label = review.read(cx).label.clone();
    let Some((read, confirmed, flags, readers)) = review.read(cx).counters(cx) else {
        window.push_notification(format!("Nothing is stored for {label} yet."), cx);
        return;
    };
    let mut goes = vec![
        plural(read, "line you read", "lines you read"),
        plural(confirmed, "confirmed unit", "confirmed units"),
        plural(flags, "flag", "flags"),
    ];
    if !readers.is_empty() {
        goes.push(format!("the {} other readers: {}", readers.len(), readers.join(", ")));
    }
    window.open_alert_dialog(cx, move |d, _, _| {
        let r = review.clone();
        d.confirm()
            .title("Reset the review counters?")
            .description(format!(
                "Resets the review of {label}. It deletes {}. Rounds, guides, pinboards, notes and review mode stay. This cannot be undone.",
                goes.join(", ")
            ))
            .on_ok(move |_, _, cx| {
                r.update(cx, |r, cx| r.reset_counters(cx));
                true
            })
    });
}

fn plural(n: usize, one: &str, more: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { more })
}

/// "today", "3 days ago": how long ago `secs` (Unix seconds) was.
fn ago(secs: i64) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    match (now - secs).max(0) / 86_400 {
        0 => "today".into(),
        1 => "yesterday".into(),
        d @ 2..=13 => format!("{d} days ago"),
        d @ 14..=59 => format!("{} weeks ago", d / 7),
        d => format!("{} months ago", d / 30),
    }
}

/// Review › Stored Review › Reviews…: the stored reviews, the most recently used first, each
/// with Discard.
pub fn open_reviews(window: &mut Window, cx: &mut App) {
    let Some(store) = super::annotations::store(cx) else {
        window.push_notification("The annotation database is not available.", cx);
        return;
    };
    let rows = store.review_summaries().unwrap_or_default();
    window.open_dialog(cx, move |dialog, _, cx| {
        let theme = cx.theme().clone();
        let list = rows.iter().map(|r| {
            let (session, label) = (r.session.id, r.label.clone());
            let mut facts = vec![
                format!("used {}", ago(r.last_used)),
                format!("{} line{} read by you", r.read_by_you, if r.read_by_you == 1 { "" } else { "s" }),
                format!("{} confirmed", r.confirmed),
                format!("{} flagged", r.flags),
            ];
            if r.session.mode {
                facts.insert(0, "review mode on".into());
            }
            if !r.readers.is_empty() {
                facts.push(format!("read by {}", r.readers.join(", ")));
            }
            h_flex()
                .gap_3()
                .py_1()
                .items_center()
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(div().text_sm().truncate().child(label.clone()))
                        .child(div().text_xs().text_color(theme.muted_foreground).truncate().child(format!("{} · {}", r.session.comparison, facts.join(" · ")))),
                )
                .child(Button::new(("discard", session as usize)).label("Discard…").xsmall().ghost().on_click(move |_, window, cx| {
                    window.close_dialog(cx);
                    confirm_discard_stored(session, label.clone(), window, cx);
                }))
        });
        let body = if rows.is_empty() {
            div().text_sm().text_color(theme.muted_foreground).child("No reviews stored yet. Review mode, agents reading a comparison and pinboards store one.").into_any_element()
        } else {
            div().id("reviews").max_h(px(460.0)).overflow_y_scroll().child(v_flex().gap_1().children(list)).into_any_element()
        };
        dialog.title(format!("Reviews  ·  {}", rows.len())).w(px(760.0)).child(body)
    });
}

/// Discard a stored review from the list (through its live review, if a tab shows it).
fn confirm_discard_stored(session: i64, label: String, window: &mut Window, cx: &mut App) {
    window.open_alert_dialog(cx, move |d, _, _| {
        let label2 = label.clone();
        d.confirm()
            .title("Discard the review?")
            .description(format!(
                "Deletes everything stored for the review of {label}: coverage, confirmations, flags, rounds, guides and pinboards. Annotations stay. This cannot be undone."
            ))
            .on_ok(move |_, window, cx| {
                let live = super::review::all(cx).into_iter().find(|r| r.read(cx).session.as_ref().is_some_and(|s| s.id == session));
                match (live, super::annotations::store(cx)) {
                    (Some(r), _) => r.update(cx, |r, cx| r.discard(cx)),
                    (None, Some(store)) => {
                        let _ = store.discard_review(session);
                    }
                    (None, None) => {}
                }
                window.push_notification(format!("Discarded the review of {label2}."), cx);
                open_reviews(window, cx);
                true
            })
    });
}

pub fn confirm_discard(review: Entity<Review>, window: &mut Window, cx: &mut App) {
    let label = review.read(cx).label.clone();
    window.open_alert_dialog(cx, move |d, _, _| {
        let r = review.clone();
        d.confirm()
            .title("Discard the review?")
            .description(format!(
                "Deletes everything review mode stored for {label}: coverage, confirmations, flags, rounds, guides and pinboards, and turns review mode off. Annotations stay. This cannot be undone."
            ))
            .on_ok(move |_, _, cx| {
                r.update(cx, |r, cx| r.discard(cx));
                true
            })
    });
}

/// The coverage breakdown, with a plain explanation of what the number means.
pub fn open_coverage(review: Entity<Review>, window: &mut Window, cx: &mut App) {
    window.open_dialog(cx, move |dialog, _, cx| {
        let theme = cx.theme().clone();
        let r = review.clone();
        let (mode, label, speed, analyzing) = {
            let rv = r.read(cx);
            (rv.mode(), rv.label.clone(), rv.speed, rv.analysis.is_none())
        };
        let total = r.update(cx, |r, _| r.total());
        let rv = r.read(cx);
        let others = rv.other_readers(cx);
        let a = rv.analysis.clone();
        let (lines_total, lines_read, units, confirmed, generated, noise) = match &a {
            Some(a) => {
                let mut lt = 0;
                let mut lr = 0;
                let mut units = 0;
                let mut conf = 0;
                let mut gen_files = 0;
                let mut noise = 0;
                for f in &a.files {
                    if f.generated {
                        gen_files += 1;
                        continue;
                    }
                    for l in &f.lines {
                        lt += 1;
                        if rv.line_read(l.hash, l.cost) >= l.cost * 0.999 {
                            lr += 1;
                        }
                    }
                    units += f.units.len();
                    conf += f.units.iter().filter(|u| rv.confirmed.contains(&u.hash)).count();
                    noise += f.units.iter().filter(|u| u.noise.is_some()).count();
                }
                (lt, lr, units, conf, gen_files, noise)
            }
            None => (0, 0, 0, 0, 0, 0),
        };
        let flags_q = rv.flags.iter().filter(|f| f.kind == "?").count();
        let flags_x = rv.flags.iter().filter(|f| f.kind == "!").count();
        let minutes = rv.reading_seconds() / 60.0;
        let since = rv.since.as_ref().map(|(n, _)| *n);
        let muted = theme.muted_foreground;
        let para = |t: &str| div().text_sm().text_color(muted).child(t.to_string());
        let stat = |k: &str, v: String| h_flex().gap_2().text_sm().child(div().w(px(170.0)).text_color(muted).child(k.to_string())).child(div().child(v));
        let numbers = v_flex()
            .gap_1()
            .child(
                h_flex()
                    .gap_3()
                    .items_baseline()
                    .child(div().text_2xl().font_weight(gpui::FontWeight::SEMIBOLD).child(if mode { pct(total) } else { "off".into() }))
                    .child(div().text_sm().text_color(muted).child(if !mode {
                        "Review mode is off for this comparison.".to_string()
                    } else if analyzing {
                        "analyzing the comparison…".to_string()
                    } else {
                        format!("read by you · {lines_read} of {lines_total} changed lines")
                    })),
            )
            .when_mode(mode && !analyzing, |el| {
                el.child(stat("Units confirmed", format!("{confirmed} of {units}")))
                    .child(stat("Your flags", format!("{flags_x} concerns (!), {flags_q} unclear (?)")))
                    .child(stat("Reading time", format!("{minutes:.0} min at {}", speed.label().to_lowercase())))
                    .children(others.iter().map(|(name, s)| stat(&format!("Read by {name}"), pct(*s))))
                    .child(stat("Set aside", format!("{noise} noise units (moved, renamed, formatting) cost almost nothing; {generated} generated files are not counted")))
                    .child(stat("Rounds", since.map_or("none finished yet".into(), |n| format!("round {n} is the last snapshot"))))
            });
        let how = v_flex()
            .gap_2()
            .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child("How coverage works"))
            .child(para(&format!(
                "Coverage belongs to this comparison ({label}), not to a tab or a tour. Whatever brings changed lines on screen adds to it: you scrolling, a tour, an agent's goto. It adds up across sessions until you clear it."
            )))
            .child(para("A changed line (added, removed or replaced) counts as read when it was on screen long enough while you were using this window. The reading speed sets how long: at normal speed about two lines a second, shared by everything visible, so a full screen takes about half a minute, and lines near the cursor are read first. Unchanged lines don't count."))
            .child(para("Nothing counts while the window is in the background or a dialog is open, after a minute without input, or while you scroll faster than half a screen a second."))
            .child(para("When the code changes, changed lines count as unread again; lines that stayed the same keep their state. A short closing brace costs less than a long condition; moved code, pure renames, formatting and generated files cost almost nothing."))
            .child(para("Names this change added are underlined green, changed ones blue, removed ones red, so you see whether a call goes to known code or to code the change just wrote. Inside a long function its first line stays at the top."))
            .child(para("It measures what was on screen, not what you understood. Confirm a unit with x when you have checked it, and flag lines with ? (unclear) or ! (concern) to come back to them. The state lane beside the line numbers shows it: bright while unread, faint once read."));
        let actions = h_flex()
            .gap_2()
            .flex_wrap()
            .child({
                let r = r.clone();
                Button::new("cov-mode").small().label(if mode { "Turn Review Mode Off" } else { "Turn Review Mode On" }).on_click(move |_, window, cx| {
                    let on = !r.read(cx).mode();
                    r.update(cx, |r, cx| r.set_mode(on, cx));
                    window.close_dialog(cx);
                })
            })
            .when_mode(mode, |el| {
                let (r1, r2) = (r.clone(), r.clone());
                el.child(Button::new("cov-rest").small().label("Mark Rest as Read").on_click(move |_, _, cx| r1.update(cx, |r, cx| r.mark_rest_read(cx))))
                    .child(Button::new("cov-clear").small().danger().label("Clear Coverage…").on_click(move |_, window, cx| {
                        window.close_dialog(cx);
                        confirm_clear(r2.clone(), window, cx);
                    }))
            });
        dialog.title(format!("Review · {label}")).w(px(720.0)).child(v_flex().gap_4().child(numbers).child(actions).child(how))
    });
}

trait WhenMode: Sized {
    fn when_mode(self, cond: bool, f: impl FnOnce(Self) -> Self) -> Self {
        if cond { f(self) } else { self }
    }
}
impl<T: IntoElement> WhenMode for T {}
