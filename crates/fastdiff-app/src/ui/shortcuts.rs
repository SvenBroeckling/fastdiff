//! F1: the keyboard shortcuts, filtered by what is typed.

use gpui::{
    App, AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render, StatefulInteractiveElement as _,
    Styled as _, Subscription, Window, div, px, InteractiveElement as _,
};
use gpui_component::{
    ActiveTheme as _, WindowExt as _, h_flex,
    input::{Input, InputEvent, InputState},
    v_flex,
};

use super::actions::SHORTCUTS;

pub struct ShortcutsHelp {
    input: Entity<InputState>,
    query: String,
    _sub: Subscription,
}

/// Whether every word of `query` is in the keys or the description (case-insensitive).
pub fn matches(query: &str, keys: &str, what: &str) -> bool {
    let hay = format!("{keys} {what}").to_lowercase();
    query.to_lowercase().split_whitespace().all(|w| hay.contains(w))
}

impl ShortcutsHelp {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Type to filter keys and descriptions…"));
        let sub = cx.subscribe(&input, |this: &mut Self, input, ev: &InputEvent, cx| {
            if let InputEvent::Change = ev {
                this.query = input.read(cx).value().to_string();
                cx.notify();
            }
        });
        Self { input, query: String::new(), _sub: sub }
    }

    fn shown(&self) -> impl Iterator<Item = &'static (&'static str, &'static str)> + '_ {
        SHORTCUTS.iter().filter(|(k, w)| matches(&self.query, k, w))
    }
}

impl Render for ShortcutsHelp {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let rows: Vec<_> = self
            .shown()
            .map(|(keys, what)| {
                h_flex()
                    .gap_4()
                    .text_sm()
                    .child(div().w(px(300.0)).flex_none().font_family(theme.mono_font_family.clone()).child(*keys))
                    .child(div().text_color(theme.muted_foreground).child(*what))
            })
            .collect();
        let empty = rows.is_empty();
        v_flex()
            .gap_3()
            .child(Input::new(&self.input))
            .child(
                div()
                    .id("shortcut-list")
                    .h(px(440.0))
                    .overflow_y_scroll()
                    .child(v_flex().gap_1().children(rows))
                    .when(empty, |el| {
                        el.child(div().text_sm().text_color(theme.muted_foreground).child("No shortcut matches."))
                    }),
            )
    }
}

use gpui::prelude::FluentBuilder as _;

/// Open the help with the filter focused, so typing filters right away.
pub fn open(window: &mut Window, cx: &mut App) {
    let view = cx.new(|cx| ShortcutsHelp::new(window, cx));
    let input = view.read(cx).input.clone();
    window.open_dialog(cx, move |dialog, _, _| dialog.title("Keyboard Shortcuts").w(px(720.0)).child(view.clone()));
    // After opening: the dialog takes the focus and remembers what had it before.
    input.update(cx, |i, cx| i.focus(window, cx));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_by_words() {
        assert!(matches("", "F1", "This list"));
        assert!(matches("tab close", "Middle click (tab)", "Close the tab"));
        assert!(matches("CTRL+P", "Ctrl+P", "Go to file"));
        assert!(!matches("tab zoom", "Middle click (tab)", "Close the tab"));
        let n = SHORTCUTS.iter().filter(|(k, w)| matches("definition", k, w)).count();
        assert_eq!(n, 3);
    }
}
