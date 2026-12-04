//! Ctrl+Shift+P: every command of the menus (and a few more), filtered as you type.

use gpui::{
    Action, App, AppContext as _, Context, FocusHandle, Keystroke, OwnedMenuItem, ParentElement as _, Styled as _,
    Task, Window, div, px,
};
use gpui_component::{
    ActiveTheme as _, IndexPath, WindowExt as _, global_state::GlobalState, h_flex,
    kbd::Kbd,
    list::{List, ListDelegate, ListItem, ListState},
};

use super::actions::*;

pub struct Command {
    /// "View › Theme › Dark"
    pub label: String,
    pub keys: String,
    pub action: Box<dyn Action>,
}

/// Commands that are not in the menus.
fn extra() -> Vec<(&'static str, Box<dyn Action>)> {
    vec![
        ("Navigation › Focus File List / Comparison", Box::new(FocusNavigation)),
        ("Navigation › Keep File Open in a Tab", Box::new(KeepOpen)),
        ("Navigation › Scroll Comparison Down", Box::new(ScrollPreviewDown)),
        ("Navigation › Scroll Comparison Up", Box::new(ScrollPreviewUp)),
        ("Navigation › Next Tab", Box::new(NextTab)),
        ("Navigation › Previous Tab", Box::new(PrevTab)),
    ]
}

fn walk(prefix: &str, items: &[OwnedMenuItem], out: &mut Vec<(String, Box<dyn Action>)>) {
    for item in items {
        match item {
            OwnedMenuItem::Action { name, action, .. } => out.push((format!("{prefix} › {name}"), action.boxed_clone())),
            OwnedMenuItem::Submenu(sub) => walk(&format!("{prefix} › {}", sub.name), &sub.items, out),
            _ => {}
        }
    }
}

/// All commands, with the keys that run them where the focus was (`focus`).
pub fn commands(focus: Option<&FocusHandle>, window: &Window, cx: &App) -> Vec<Command> {
    let mut all = Vec::new();
    for menu in GlobalState::global(cx).app_menus() {
        walk(&menu.name, &menu.items, &mut all);
    }
    for (label, action) in extra() {
        if !all.iter().any(|(_, a)| a.partial_eq(&*action)) {
            all.push((label.to_string(), action));
        }
    }
    all.into_iter()
        .map(|(label, action)| {
            let binding = match focus {
                Some(f) => window.highest_precedence_binding_for_action_in(&*action, f),
                None => window.highest_precedence_binding_for_action(&*action),
            };
            let keys = binding
                .map(|b| {
                    b.keystrokes()
                        .iter()
                        .map(|k| Kbd::format(&Keystroke { modifiers: *k.modifiers(), key: k.key().into(), key_char: None }))
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default();
            Command { label, keys, action }
        })
        .collect()
}

/// Whether every word of `query` is in `label` or `keys` (case-insensitive).
pub fn matches(query: &str, label: &str, keys: &str) -> bool {
    let hay = format!("{label} {keys}").to_lowercase();
    query.to_lowercase().split_whitespace().all(|w| hay.contains(w))
}

pub struct PaletteDelegate {
    all: Vec<Command>,
    shown: Vec<usize>,
    selected: Option<usize>,
    /// Commands run where the focus was before the palette opened.
    target: Option<FocusHandle>,
}

impl ListDelegate for PaletteDelegate {
    type Item = ListItem;

    fn perform_search(&mut self, query: &str, _: &mut Window, cx: &mut Context<ListState<Self>>) -> Task<()> {
        self.shown = (0..self.all.len()).filter(|&i| matches(query, &self.all[i].label, &self.all[i].keys)).collect();
        self.selected = (!self.shown.is_empty()).then_some(0);
        cx.notify();
        Task::ready(())
    }

    fn items_count(&self, _: usize, _: &App) -> usize {
        self.shown.len()
    }

    fn render_item(&mut self, ix: IndexPath, _: &mut Window, cx: &mut Context<ListState<Self>>) -> Option<ListItem> {
        let c = self.all.get(*self.shown.get(ix.row)?)?;
        let theme = cx.theme();
        Some(
            ListItem::new(ix.row).selected(self.selected == Some(ix.row)).child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .text_sm()
                    .child(div().flex_1().min_w_0().truncate().child(c.label.clone()))
                    .child(
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .font_family(theme.mono_font_family.clone())
                            .child(c.keys.clone()),
                    ),
            ),
        )
    }

    fn set_selected_index(&mut self, ix: Option<IndexPath>, _: &mut Window, cx: &mut Context<ListState<Self>>) {
        self.selected = ix.map(|i| i.row);
        cx.notify();
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<ListState<Self>>) {
        let Some(c) = self.selected.and_then(|s| self.shown.get(s)).and_then(|&i| self.all.get(i)) else { return };
        let action = c.action.boxed_clone();
        window.close_dialog(cx);
        match &self.target {
            Some(f) => {
                f.focus(window, cx);
                f.dispatch_action(&*action, window, cx);
            }
            None => window.dispatch_action(action, cx),
        }
    }

    fn cancel(&mut self, window: &mut Window, cx: &mut Context<ListState<Self>>) {
        window.close_dialog(cx);
    }
}

pub fn open(window: &mut Window, cx: &mut App) {
    let target = window.focused(cx);
    let all = commands(target.as_ref(), window, cx);
    let delegate = PaletteDelegate { shown: (0..all.len()).collect(), all, selected: Some(0), target };
    let list = cx.new(|cx| ListState::new(delegate, window, cx).searchable(true));
    let focus = list.clone();
    window.open_dialog(cx, move |dialog, _, _| {
        dialog
            .title("Commands")
            .w(px(720.0))
            .child(div().h(px(420.0)).child(List::new(&list).search_placeholder("Type a command…")))
    });
    // After opening: the dialog takes the focus and remembers what had it before.
    focus.update(cx, |l, cx| l.focus(window, cx));
}

#[cfg(test)]
mod tests {
    #[test]
    fn filter() {
        assert!(super::matches("theme dark", "View › Theme › Dark", ""));
        assert!(super::matches("ctrl+p", "Edit › Go to File…", "Ctrl+P"));
        assert!(!super::matches("theme zoom", "View › Theme › Dark", ""));
    }
}
