//! The picker for go to definition when a name has several definitions.

use gpui::{App, AppContext as _, Context, Entity, ParentElement as _, Styled as _, Task, WeakEntity, Window, div, px};
use gpui_component::{
    ActiveTheme as _, IndexPath, WindowExt as _, h_flex,
    list::{List, ListDelegate, ListItem, ListState},
};

use super::file_view::FileDiffView;
use crate::definition::Definition;

pub struct DefinitionsDelegate {
    view: WeakEntity<FileDiffView>,
    /// File pane the lookup started in.
    pane: usize,
    all: Vec<Definition>,
    /// Indices into `all` matching the filter.
    shown: Vec<usize>,
    selected: Option<usize>,
    /// Opened with gD / Ctrl+F12: the definition goes to a new tab.
    new_tab: bool,
}

impl ListDelegate for DefinitionsDelegate {
    type Item = ListItem;

    fn perform_search(&mut self, query: &str, _: &mut Window, cx: &mut Context<ListState<Self>>) -> Task<()> {
        let q = query.to_lowercase();
        self.shown = (0..self.all.len())
            .filter(|&i| {
                let d = &self.all[i];
                q.is_empty()
                    || d.path.as_deref().unwrap_or("").to_lowercase().contains(&q)
                    || d.snippet.to_lowercase().contains(&q)
                    || d.kind.contains(&q)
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
        let d = self.all.get(*self.shown.get(ix.row)?)?;
        let theme = cx.theme();
        let place = format!("{}:{}", d.path.as_deref().unwrap_or("this file"), d.line + 1);
        Some(
            ListItem::new(ix.row).selected(self.selected == Some(ix.row)).child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .text_sm()
                    .child(div().w(px(72.0)).flex_none().text_color(theme.muted_foreground).child(d.kind.clone()))
                    .child(div().w(px(260.0)).flex_none().truncate().child(place))
                    .child(div().min_w_0().truncate().font_family(theme.mono_font_family.clone()).child(d.snippet.clone())),
            ),
        )
    }

    fn set_selected_index(&mut self, ix: Option<IndexPath>, _: &mut Window, cx: &mut Context<ListState<Self>>) {
        self.selected = ix.map(|i| i.row);
        cx.notify();
    }

    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<ListState<Self>>) {
        let Some(def) = self.selected.and_then(|s| self.shown.get(s)).and_then(|&i| self.all.get(i)).cloned() else {
            return;
        };
        window.close_dialog(cx);
        let (pane, new_tab) = (self.pane, self.new_tab || secondary);
        if let Some(v) = self.view.upgrade() {
            v.update(cx, |v, cx| {
                v.focus_view(window, cx);
                v.go_definition(&def, pane, new_tab, window, cx);
            });
        }
    }

    fn cancel(&mut self, window: &mut Window, cx: &mut Context<ListState<Self>>) {
        window.close_dialog(cx);
    }
}

/// Let the user pick one of `defs` of `word`, found from file pane `pane` of `view`.
pub fn open(view: Entity<FileDiffView>, word: String, pane: usize, defs: Vec<Definition>, new_tab: bool, window: &mut Window, cx: &mut App) {
    let count = defs.len();
    let delegate = DefinitionsDelegate {
        view: view.downgrade(),
        pane,
        shown: (0..defs.len()).collect(),
        all: defs,
        selected: Some(0),
        new_tab,
    };
    let list = cx.new(|cx| ListState::new(delegate, window, cx).searchable(true));
    let focus = list.clone();
    window.open_dialog(cx, move |dialog, _, _| {
        dialog
            .title(format!("Definitions of {word}  ·  {count}"))
            .w(px(900.0))
            .child(div().h(px(380.0)).child(List::new(&list).search_placeholder("Filter by path or text…  (Ctrl+Enter: new tab)")))
    });
    // After opening: the dialog takes the focus and remembers what had it before.
    focus.update(cx, |l, cx| l.focus(window, cx));
}
