//! The menu bar in the title bar, with mnemonics: Alt+F opens File, and so on (the first
//! letter of each menu, underlined). Modelled on gpui-component's AppMenuBar, which has no
//! way to open a menu from the keyboard.

use gpui::{
    App, AppContext as _, Context, DismissEvent, Entity, FocusHandle, Focusable as _, InteractiveElement as _,
    IntoElement, MouseButton, OwnedMenu, OwnedMenuItem, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, anchored, deferred, div,
    prelude::FluentBuilder as _, px,
};
use super::actions::{MenuLeft, MenuRight};
use gpui_component::{
    ActiveTheme as _,
    global_state::GlobalState,
    h_flex,
    menu::{PopupMenu, PopupMenuItem},
};

pub struct MenuBar {
    menus: Vec<OwnedMenu>,
    open: Option<usize>,
    popup: Option<Entity<PopupMenu>>,
    /// Where the focus was before a menu opened: menu actions go there, and it returns there.
    return_focus: Option<FocusHandle>,
    _sub: Option<Subscription>,
}

impl MenuBar {
    pub fn new(cx: &mut App) -> Entity<Self> {
        cx.new(|cx| {
            let mut this = Self { menus: Vec::new(), open: None, popup: None, return_focus: None, _sub: None };
            this.reload(cx);
            this
        })
    }

    /// Take the menus from the app again (after `menus::install`).
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.menus = GlobalState::global(cx).app_menus().to_vec();
        self.open = None;
        self.popup = None;
        cx.notify();
    }

    /// Open menu `ix` (or close it when it is open).
    pub fn toggle(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.open == Some(ix) {
            self.close(window, cx);
        } else {
            self.open(ix, window, cx);
        }
    }

    /// Whether a menu is open (tests).
    #[cfg(test)]
    pub fn open_menu(&self) -> Option<usize> {
        self.open
    }

    pub fn open(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.menus.get(ix).cloned() else { return };
        if self.open.is_none() {
            self.return_focus = window.focused(cx);
        }
        let context = self.return_focus.clone();
        let popup = PopupMenu::build(window, cx, move |m, window, cx| {
            let m = match context {
                Some(f) => m.action_context(f),
                None => m,
            };
            add_items(m, menu.items.clone(), window, cx)
        });
        self._sub = Some(cx.subscribe_in(&popup, window, |this, _, _: &DismissEvent, window, cx| this.close(window, cx)));
        popup.read(cx).focus_handle(cx).focus(window, cx);
        self.popup = Some(popup);
        self.open = Some(ix);
        cx.notify();
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.open.take().is_none() {
            return;
        }
        self.popup = None;
        self._sub = None;
        if let Some(f) = self.return_focus.take() {
            f.focus(window, cx);
        }
        cx.notify();
    }

    fn step(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(ix), n) = (self.open, self.menus.len() as isize) else { return };
        let next = (ix as isize + delta).rem_euclid(n.max(1)) as usize;
        self.open(next, window, cx);
    }
}

fn add_items(mut m: PopupMenu, items: Vec<OwnedMenuItem>, window: &mut Window, cx: &mut Context<PopupMenu>) -> PopupMenu {
    for item in items {
        m = match item {
            OwnedMenuItem::Action { name, action, checked, disabled, .. } => {
                m.item(PopupMenuItem::new(name).action(action.boxed_clone()).disabled(disabled).checked(checked))
            }
            OwnedMenuItem::Separator => m.separator(),
            OwnedMenuItem::Submenu(sub) => {
                let name = sub.name.clone();
                m.submenu(name, window, cx, move |m, window, cx| add_items(m, sub.items.clone(), window, cx))
            }
            OwnedMenuItem::SystemMenu(_) => m,
        };
    }
    m
}

impl Render for MenuBar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        h_flex()
            .id("menu-bar")
            .key_context("MenuBar")
            .gap_x_1()
            .on_action(cx.listener(|this, _: &MenuLeft, window, cx| this.step(-1, window, cx)))
            .on_action(cx.listener(|this, _: &MenuRight, window, cx| this.step(1, window, cx)))
            .children(self.menus.iter().enumerate().map(|(ix, menu)| {
                let open = self.open == Some(ix);
                let name: SharedString = menu.name.clone();
                let (first, rest) = name.split_at(name.chars().next().map_or(0, char::len_utf8));
                div()
                    .id(("menu", ix))
                    .debug_selector(move || format!("menu:{ix}"))
                    .relative()
                    .child(
                        h_flex()
                            .px_2()
                            .py_0p5()
                            .rounded_md()
                            .text_sm()
                            .cursor_pointer()
                            .when(open, |el| el.bg(theme.accent))
                            .when(!open, |el| el.hover(|s| s.bg(theme.accent.opacity(0.6))))
                            .child(div().underline().child(first.to_string()))
                            .child(rest.to_string())
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, window, cx| {
                                    // Not a window drag.
                                    window.prevent_default();
                                    cx.stop_propagation();
                                    this.toggle(ix, window, cx);
                                }),
                            ),
                    )
                    .on_hover(cx.listener(move |this, hovered: &bool, window, cx| {
                        if *hovered && this.open.is_some_and(|o| o != ix) {
                            this.open(ix, window, cx);
                        }
                    }))
                    .when_some(self.popup.clone().filter(|_| open), |el, popup| {
                        el.child(deferred(
                            anchored()
                                .anchor(gpui::Anchor::TopLeft)
                                .snap_to_window_with_margin(px(8.))
                                .child(div().occlude().top_1().child(popup)),
                        ))
                    })
            }))
    }
}
