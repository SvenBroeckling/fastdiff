//! Floating cards over the comparison (the tour card) that the user drags by their header.
//! Where a card was dragged to is kept in the settings; a double click on the header puts it
//! back. A card always stays inside the comparison area, also when the window gets smaller.

use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    AnyElement, Context, DispatchPhase, DragMoveEvent, MouseUpEvent, WeakEntity, IntoElement, MouseButton, MouseDownEvent, Pixels, Point, Render, Size,
    Styled as _, Window, canvas, div,
};

use super::{Workspace, state};
use crate::config::CardPos;

/// The tour card's place until the user moves it.
pub const TOUR_DEFAULT: CardPos = CardPos { right: 24.0, top: 96.0 };
/// The tour card's width.
pub const TOUR_WIDTH: f32 = 400.0;
/// How much of a card stays in the area at least: its header.
const HEADER: f32 = 44.0;

/// What a card drag carries (gpui's drag and drop): the drag itself is handled by
/// `Workspace::drag_card`.
pub struct CardDrag;

impl Render for CardDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

/// A drag of a card going on: where the mouse and the card were when it started.
#[derive(Clone, Copy)]
pub struct Grab {
    mouse: Point<Pixels>,
    start: CardPos,
}

/// `pos` moved so that a card of `width` stays inside an `area` (unknown: zero), header first.
pub fn clamp(pos: CardPos, width: f32, area: Size<Pixels>) -> CardPos {
    let (w, h) = (f32::from(area.width), f32::from(area.height));
    if w <= 0.0 || h <= 0.0 {
        return pos;
    }
    CardPos { right: pos.right.clamp(0.0, (w - width).max(0.0)), top: pos.top.clamp(0.0, (h - HEADER).max(0.0)) }
}

/// An empty element that records the size of the area it fills, for clamping the cards. A
/// new size draws the window again, so cards move along at once.
pub fn measure(size: Rc<Cell<Size<Pixels>>>) -> AnyElement {
    canvas(
        move |bounds, window, _| {
            if size.get() != bounds.size {
                size.set(bounds.size);
                window.request_animation_frame();
            }
        },
        |_, _, _, _| {},
    )
    .absolute()
    .size_full()
    .into_any_element()
}

/// While a card is grabbed: an empty element that ends the drag on the next mouse up, wherever
/// the mouse is (also outside the window, where no drop target is).
pub fn release_watch(ws: WeakEntity<Workspace>) -> AnyElement {
    canvas(
        |_, _, _| {},
        move |_, _, window, _| {
            let ws = ws.clone();
            window.on_mouse_event(move |ev: &MouseUpEvent, phase, _, cx| {
                if phase == DispatchPhase::Bubble && ev.button == MouseButton::Left {
                    let _ = ws.update(cx, |w, cx| w.drop_card(cx));
                }
            });
        },
    )
    .absolute()
    .size_0()
    .into_any_element()
}

impl Workspace {
    /// Where the tour card is: dragged now, else saved, else its default place; inside the area.
    pub(super) fn tour_card_pos(&self, cx: &gpui::App) -> CardPos {
        let pos = self.card_live.or(state::settings(cx).tour_card).unwrap_or(TOUR_DEFAULT);
        clamp(pos, TOUR_WIDTH, self.main_size.get())
    }

    /// Mouse down on a card's header: a double click puts the card back, else a drag may start.
    pub(super) fn grab_card(&mut self, ev: &MouseDownEvent, cx: &mut Context<Self>) {
        if ev.button != MouseButton::Left {
            return;
        }
        if ev.click_count >= 2 {
            self.card_grab = None;
            self.card_live = None;
            state::update_settings(cx, |s| s.tour_card = None);
            cx.notify();
            return;
        }
        self.card_grab = Some(Grab { mouse: ev.position, start: self.tour_card_pos(cx) });
    }

    /// The mouse moves while a card is dragged: the card follows, inside the area.
    pub(super) fn drag_card(&mut self, ev: &DragMoveEvent<CardDrag>, cx: &mut Context<Self>) {
        let Some(g) = self.card_grab else { return };
        let d = ev.event.position - g.mouse;
        let pos = CardPos { right: g.start.right - f32::from(d.x), top: g.start.top + f32::from(d.y) };
        self.card_live = Some(clamp(pos, TOUR_WIDTH, ev.bounds.size));
        cx.notify();
    }

    /// The drag ended: keep the place in the settings.
    pub(super) fn drop_card(&mut self, cx: &mut Context<Self>) {
        self.card_grab = None;
        if let Some(pos) = self.card_live.take() {
            state::update_settings(cx, |s| s.tour_card = Some(pos));
        }
        cx.notify();
    }
}
