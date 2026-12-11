//! What agents say they are working on (the MCP tool `set_status`), shown in the window while
//! they research, until they show their result.

use std::time::{Duration, Instant};

use gpui::{App, BorrowAppContext as _, Context, Global, IntoElement, ParentElement as _, Styled as _, div, prelude::FluentBuilder as _, px};
use gpui_component::{
    ActiveTheme as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};

use super::Workspace;

/// A status goes away when its agent makes no tool call for this long.
pub const STALE: Duration = Duration::from_secs(15 * 60);

/// Statuses longer than this are cut (the indicator is one line).
const MAX_CHARS: usize = 200;

#[derive(Debug, Clone, PartialEq)]
pub struct Status {
    /// The agent's connection or session (or its name without one).
    pub key: String,
    /// Shown as "<agent> is working".
    pub agent: String,
    /// The agent's session label, shown after its name.
    pub label: Option<String>,
    pub message: String,
    /// When the agent started working (its first status since the last clear).
    pub since: Instant,
    /// Its last tool call.
    pub seen: Instant,
}

/// The statuses of all agents, oldest first. One per agent.
#[derive(Debug, Default)]
pub struct Statuses {
    list: Vec<Status>,
}

impl Global for Statuses {}

impl Statuses {
    pub fn list(&self) -> &[Status] {
        &self.list
    }

    /// Set or replace the status of `key`. A new message keeps the time the agent started.
    pub fn set(&mut self, key: &str, agent: &str, label: Option<&str>, message: &str, now: Instant) {
        let message = one_line(message);
        let label = label.map(str::to_string);
        match self.list.iter_mut().find(|s| s.key == key) {
            Some(s) => {
                s.agent = agent.to_string();
                s.label = label;
                s.message = message;
                s.seen = now;
            }
            None => self.list.push(Status { key: key.into(), agent: agent.into(), label, message, since: now, seen: now }),
        }
    }

    /// Remove the status of `key`; false if it had none.
    pub fn clear(&mut self, key: &str) -> bool {
        let n = self.list.len();
        self.list.retain(|s| s.key != key);
        self.list.len() != n
    }

    /// The agent `key` made a tool call: its status is not stale.
    pub fn touch(&mut self, key: &str, now: Instant) {
        if let Some(s) = self.list.iter_mut().find(|s| s.key == key) {
            s.seen = now;
        }
    }

    /// Remove the statuses whose agents went quiet; true if any went.
    pub fn expire(&mut self, now: Instant) -> bool {
        let n = self.list.len();
        self.list.retain(|s| now.saturating_duration_since(s.seen) < STALE);
        self.list.len() != n
    }
}

/// The message on one line, at most `MAX_CHARS` long.
fn one_line(message: &str) -> String {
    let flat = message.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= MAX_CHARS {
        return flat;
    }
    let mut cut: String = flat.chars().take(MAX_CHARS - 1).collect();
    cut.push('…');
    cut
}

/// A session id as agents and the user see it: `s-` and its first 6 characters (the MCP tools
/// return the same).
pub fn short_session(id: &str) -> String {
    format!("s-{}", id.chars().take(6).collect::<String>())
}

/// Whether a status key is a session id (hex digits, as the MCP server makes them), not a
/// client's name: only those get an id shown.
fn is_session_id(key: &str) -> bool {
    key.len() >= 16 && key.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether the agent `key` has a status (its tabs show a dot then).
pub fn has(key: &str, cx: &App) -> bool {
    cx.try_global::<Statuses>().is_some_and(|s| s.list().iter().any(|s| s.key == key))
}

pub fn set(key: &str, agent: &str, label: Option<&str>, message: &str, cx: &mut App) {
    cx.default_global::<Statuses>();
    cx.update_global::<Statuses, _>(|s, _| s.set(key, agent, label, message, Instant::now()));
}

pub fn clear(key: &str, cx: &mut App) {
    if has(key, cx) {
        cx.update_global::<Statuses, _>(|s, _| s.clear(key));
    }
}

pub fn touch(key: &str, cx: &mut App) {
    if has(key, cx) {
        cx.update_global::<Statuses, _>(|s, _| s.touch(key, Instant::now()));
    }
}

/// Remove stale statuses; true while any are left.
fn expire(cx: &mut App) -> bool {
    let Some(s) = cx.try_global::<Statuses>() else { return false };
    let now = Instant::now();
    if s.list().iter().any(|s| now.saturating_duration_since(s.seen) >= STALE) {
        cx.update_global::<Statuses, _>(|s, _| s.expire(now));
    }
    cx.try_global::<Statuses>().is_some_and(|s| !s.list().is_empty())
}

pub fn any(cx: &App) -> bool {
    cx.try_global::<Statuses>().is_some_and(|s| !s.list().is_empty())
}

/// "42 s", "3:05", "1:02:09".
fn elapsed(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s} s"),
        60..3600 => format!("{}:{:02}", s / 60, s % 60),
        _ => format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60),
    }
}

impl Workspace {
    /// Repaint once a second while agents work, for the elapsed time, and drop stale statuses.
    /// Runs only while there is a status; the status observer starts it again.
    pub(super) fn status_changed(&mut self, cx: &mut Context<Self>) {
        cx.notify();
        if self.status_clock || !any(cx) {
            return;
        }
        self.status_clock = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let go_on = this.update(cx, |w, cx| {
                    let left = expire(cx);
                    w.status_clock = left;
                    cx.notify();
                    left
                });
                if !matches!(go_on, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    /// The strip at the top of the main area: one line per agent at work, with a dismiss button.
    pub(super) fn render_agent_status(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let list = cx.try_global::<Statuses>().map(|s| s.list().to_vec()).filter(|l| !l.is_empty())?;
        let theme = cx.theme().clone();
        let now = Instant::now();
        let rows = list.into_iter().enumerate().map(|(i, s)| {
            let t = now.saturating_duration_since(s.since);
            // A calm pulse: the dot dims every other second.
            let dim = t.as_secs() % 2 == 1;
            let key = s.key.clone();
            let session = self.client_session(&s.key).or_else(|| is_session_id(&s.key).then(|| short_session(&s.key)));
            let about = [s.label.clone(), session].into_iter().flatten().collect::<Vec<_>>().join(", ");
            h_flex()
                .gap_2()
                .min_w_0()
                .child(div().flex_none().size(px(8.0)).rounded_full().bg(theme.primary.opacity(if dim { 0.35 } else { 1.0 })))
                .child(div().flex_none().text_color(theme.foreground).child(if about.is_empty() {
                    format!("{} is working", s.agent)
                } else {
                    format!("{} ({about}) is working", s.agent)
                }))
                .when(!s.message.is_empty(), |el| el.child(div().flex_1().min_w_0().truncate().child(s.message.clone())))
                .when(s.message.is_empty(), |el| el.child(div().flex_1()))
                .child(div().flex_none().child(elapsed(t)))
                .child(
                    Button::new(("agent-status-dismiss", i))
                        .label("×")
                        .ghost()
                        .xsmall()
                        .tooltip("Hide this until the agent sets a new status")
                        .on_click(move |_, _, cx| clear(&key, cx)),
                )
        });
        Some(
            v_flex()
                .flex_none()
                .px_3()
                .py_1()
                .gap_1()
                .text_sm()
                .text_color(theme.muted_foreground)
                .bg(theme.primary.opacity(0.08))
                .border_b_1()
                .border_color(theme.border)
                .children(rows),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bookkeeping() {
        let t0 = Instant::now();
        let mut s = Statuses::default();
        s.set("c1", "claude-code", None, "Reading the diff", t0);
        s.set("c2", "other", Some("repo"), "Tour", t0 + Duration::from_secs(5));
        // A new message replaces the old one and keeps the start time and the order.
        s.set("c1", "claude-code", Some("fastdiff"), "Writing\nthe   notes", t0 + Duration::from_secs(60));
        assert_eq!(s.list().len(), 2);
        assert_eq!((s.list()[0].message.as_str(), s.list()[0].since), ("Writing the notes", t0));
        assert_eq!(s.list()[0].label.as_deref(), Some("fastdiff"));
        // Clearing one leaves the other.
        assert!(s.clear("c1"));
        assert!(!s.clear("c1"));
        assert_eq!(s.list()[0].key, "c2");
        // Stale after STALE without a call; a call keeps it.
        s.set("c3", "x", None, "y", t0);
        s.touch("c3", t0 + STALE);
        assert!(s.expire(t0 + STALE + Duration::from_secs(5)));
        assert_eq!(s.list().iter().map(|s| s.key.as_str()).collect::<Vec<_>>(), ["c3"]);
        assert!(!s.expire(t0 + STALE + Duration::from_secs(6)));
        assert!(s.expire(t0 + STALE * 2));
        assert!(s.list().is_empty());
    }

    #[test]
    fn messages_and_times() {
        assert_eq!(one_line("a\n b"), "a b");
        let long = one_line(&"x".repeat(500));
        assert_eq!(long.chars().count(), MAX_CHARS);
        assert!(long.ends_with('…'));
        assert_eq!(elapsed(Duration::from_secs(42)), "42 s");
        assert_eq!(elapsed(Duration::from_secs(185)), "3:05");
        assert_eq!(elapsed(Duration::from_secs(3729)), "1:02:09");
        // A status of a client without a session shows no made-up id.
        assert!(is_session_id("3f2a9c1b77aa0b12c3d4e5f6a7b8c9d0"));
        assert!(!is_session_id("claude-code") && !is_session_id("cafe"));
    }
}
