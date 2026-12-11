//! Dialogs for adding and managing named bookmarks.

use gpui::{
    App, AppContext as _, Entity, ParentElement as _, Styled as _, WeakEntity, Window, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme as _, IconName, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    v_flex,
};

use super::Workspace;
use super::state;
use crate::config::Bookmark;

/// Ask for a name and save `draft` as a bookmark.
pub fn open_add(draft: Bookmark, window: &mut Window, cx: &mut App) {
    let input = cx.new(|cx| {
        let mut s = InputState::new(window, cx).placeholder("Bookmark name");
        s.set_value(draft.name.clone(), window, cx);
        s
    });
    let save = {
        let input = input.clone();
        let draft = draft.clone();
        move |cx: &mut App| {
            let mut b = draft.clone();
            let name = input.read(cx).value().trim().to_string();
            if !name.is_empty() {
                b.name = name;
            }
            state::update_bookmarks(cx, |list| list.push(b));
        }
    };
    let save_enter = save.clone();
    window.subscribe(&input, cx, move |_, ev: &InputEvent, window, cx| {
        if let InputEvent::PressEnter { .. } = ev {
            save_enter(cx);
            window.close_dialog(cx);
        }
    })
    .detach();
    let location = draft.location();
    let focus = input.clone();
    window.open_dialog(cx, move |dialog, _, cx| {
        let save = save.clone();
        dialog
            .title("Add Bookmark")
            .w(px(560.0))
            .child(
                v_flex()
                    .gap_2()
                    .child(Input::new(&input))
                    .child(div().text_xs().text_color(cx.theme().muted_foreground).child(location.clone())),
            )
            .footer(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap_2()
                    .child(Button::new("cancel").label("Cancel").on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(Button::new("save").label("Add Bookmark").primary().on_click(move |_, window, cx| {
                        save(cx);
                        window.close_dialog(cx);
                    })),
            )
    });
    focus.update(cx, |s, cx| s.focus(window, cx));
}

/// List all bookmarks with rename, go to and delete.
pub fn open_manage(workspace: WeakEntity<Workspace>, window: &mut Window, cx: &mut App) {
    // Name inputs are created once, keyed by bookmark id; renames are saved as they are typed.
    let inputs: Vec<(u64, Entity<InputState>)> = state::bookmarks(cx)
        .to_vec()
        .into_iter()
        .map(|b| {
            let input = cx.new(|cx| {
                let mut s = InputState::new(window, cx);
                s.set_value(b.name.clone(), window, cx);
                s
            });
            let id = b.id;
            cx.subscribe(&input, move |input, ev: &InputEvent, cx| {
                if let InputEvent::Change = ev {
                    let name = input.read(cx).value().trim().to_string();
                    if !name.is_empty() {
                        state::update_bookmarks(cx, |list| {
                            if let Some(b) = list.iter_mut().find(|b| b.id == id) {
                                b.name = name;
                            }
                        });
                    }
                }
            })
            .detach();
            (id, input)
        })
        .collect();

    window.open_dialog(cx, move |dialog, _, cx| {
        let theme = cx.theme();
        let list = state::bookmarks(cx).to_vec();
        // The dialog body scrolls: a list of its own with a fixed height would clip the rows.
        let mut body = v_flex().gap_2();
        if list.is_empty() {
            body = body.child(
                div()
                    .py_4()
                    .text_color(theme.muted_foreground)
                    .child("No bookmarks yet. Press Ctrl+B in a file comparison to add one."),
            );
        }
        for (ix, b) in list.iter().enumerate() {
            let Some((_, input)) = inputs.iter().find(|(id, _)| *id == b.id) else { continue };
            let id = b.id;
            let ws = workspace.clone();
            let target = b.clone();
            body = body.child(
                h_flex()
                    .gap_2()
                    .items_start()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(Input::new(input).small())
                            .child(div().text_xs().text_color(theme.muted_foreground).truncate().child(match b.mark {
                                Some(m) => format!("mark '{m}  ·  {}", b.location()),
                                None => b.location(),
                            })),
                    )
                    .child(
                        Button::new(("go", ix)).label("Open").small().primary().on_click(move |_, window, cx| {
                            window.close_dialog(cx);
                            let target = target.clone();
                            let _ = ws.update(cx, |ws, cx| ws.goto_bookmark(&target, window, cx));
                        }),
                    )
                    .child(
                        Button::new(("del", ix))
                            .icon(IconName::Delete)
                            .small()
                            .ghost()
                            .tooltip("Delete bookmark")
                            .on_click(move |_, _, cx| {
                                state::update_bookmarks(cx, |list| list.retain(|b| b.id != id));
                            }),
                    ),
            );
        }
        dialog
            .title("Bookmarks")
            .w(px(720.0))
            .child(body)
            .when(!list.is_empty(), |d| {
                d.footer(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child("Names are saved as you type."),
                )
            })
    });
}
