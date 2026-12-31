//! A finger on the listing. GPUI turns a drag into a scroll and a quick tap into a click, so a swipe never
//! starts a selection band. This adds the rest: press and hold picks rows, taps then toggle them, and rows
//! grow to a finger's size. Mouse and touchpad input never comes through here.
use crate::state::Shell;
use gpui::{
    div, prelude::*, px, AnyElement, Context, LongPressEvent, Pixels, Point, ScrollDelta,
    ScrollEvent, ScrollSource, TouchPhase, Window,
};

/// The least a row may be tall under a finger.
pub(crate) const ROW: f32 = 48.;
/// A window this narrow is a phone's, which has rows this tall from its first frame.
const PHONE_WIDTH: f32 = 480.;

/// How far a finger's drag moves the content, one pixel for each it travels; GPUI adds its own momentum.
pub(crate) fn pan(event: &ScrollEvent) -> Option<f32> {
    match (event.source, event.delta) {
        (ScrollSource::Touch, ScrollDelta::Pixels(delta)) => Some(-f32::from(delta.y)),
        _ => None,
    }
}

fn phone(window: &Window) -> bool {
    f32::from(window.viewport_size().width) <= PHONE_WIDTH
}

impl Shell {
    /// Whether a tap toggles rows on this side rather than opening them.
    pub(crate) fn touch_picking(&self, side: usize) -> bool {
        self.panes[side]
            .as_ref()
            .is_some_and(|host| host.input.selection.picking())
    }

    /// Ends the picking a hold began, with its rows; false when none was under way.
    pub(crate) fn leave_touch_picking(&mut self, side: usize, cx: &mut Context<Self>) -> bool {
        if !self.touch_picking(side) {
            return false;
        }
        if let Some(host) = &mut self.panes[side] {
            host.input.selection.clear(&mut host.selected);
            host.input.held = None;
        }
        cx.notify();
        true
    }

    /// A phone's Back, the XF86Back key: whatever is open closes, then the picking ends, then the folder steps
    /// back. With nothing left a phone's window closes, which tells its shell to go home.
    pub(crate) fn system_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let side = self.focus_side;
        if self.overlay.is_some()
            || self.card_holds_keyboard(cx)
            || self.menu_opened()
            || self.rename.edit.is_some()
            || self.path_holds_keyboard(window, cx)
            || self.quick_look_open(cx)
        {
            window.defer(cx, |window, cx| {
                window.dispatch_keystroke(gpui::Keystroke::parse("escape").expect("a key"), cx);
            });
            return;
        }
        let Some(host) = &self.panes[side] else {
            return;
        };
        let more = self.touch_picking(side)
            || host.pane.busy()
            || host.recent.on
            || host.search.owner.active()
            || !host.nav.history.back.is_empty();
        if more {
            let _ = self.user_step(side, crate::window::navigate::Step::Back, window, cx);
        } else if phone(window) {
            self.close(window, cx);
        }
    }

    pub(crate) fn touch_pan(
        &mut self,
        side: usize,
        travel: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let now = cx.background_executor().now();
        self.touched(cx);
        let Some(host) = self.panes[side]
            .as_mut()
            .filter(|host| !host.pane.busy() && host.input.band.is_none())
        else {
            return;
        };
        host.cancel_pending_input();
        host.nav.gate.navigating(host.pane.now());
        host.input.hold(&mut host.pane);
        host.input.unhover();
        let before = host.pane.scroll_y;
        host.pane.scroll_to(before + travel);
        if host.pane.scroll_y != before {
            host.nav.user_scrolled();
            let cursor = host.pane.cursor;
            host.input
                .scrolled(host.pane.scroll_y, &mut host.pane.cursor);
            if cursor != host.pane.cursor {
                host.input.cursor_settle.step(&host.pane);
            }
            host.input.moved(now);
            self.arm_input_tick(side, window, cx);
            self.notify_pane_motion(side, cx);
        }
    }

    /// A press held still picks the row under it; travelling on from there picks every row it passes.
    pub(crate) fn touch_hold(
        &mut self,
        side: usize,
        event: &LongPressEvent,
        over: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event.phase {
            TouchPhase::Started => {
                let blocked = self.pointer_input_blocked(event.start_position, cx);
                if over && !blocked && self.pick_first(side, event.start_position) {
                    // Claimed: the finger's lift is no tap, and its travel no scroll.
                    window.prevent_default();
                    cx.stop_propagation();
                    self.focus_pane(side, cx);
                    window.focus(&self.focus, cx);
                    self.keyboard.context = flea::keys::Context::Listing;
                    self.keyboard.disarm();
                    cx.notify();
                }
            }
            TouchPhase::Moved => {
                let Some(host) = &mut self.panes[side] else {
                    return;
                };
                let (Some(from), Some(to)) = (host.input.held, host.input.hit(event.position))
                else {
                    return;
                };
                if from != to && !host.pane.busy() {
                    let input = &mut host.input;
                    input
                        .selection
                        .extend(&mut host.selected, from, to, None, &input.shown);
                    input.held = Some(to);
                    host.pane.cursor = to;
                    cx.notify();
                }
            }
            TouchPhase::Ended | TouchPhase::Cancelled => {
                let held = self.panes[side]
                    .as_mut()
                    .and_then(|host| host.input.held.take());
                if held.is_some() {
                    self.touched(cx);
                }
            }
        }
    }

    fn pick_first(&mut self, side: usize, at: Point<Pixels>) -> bool {
        let Some(host) = self.panes[side].as_mut().filter(|host| !host.pane.busy()) else {
            return false;
        };
        let current = host
            .input
            .frame
            .is_some_and(|frame| frame.listing == host.pane.held.listing);
        let Some(row) = host.input.hit(at).filter(|_| current) else {
            return false;
        };
        host.nav.clear_locating_size_marks();
        host.nav.landed = None;
        host.input.pulled = None;
        host.input.unhover();
        host.input.selection.pick(&mut host.selected, row);
        host.input.held = Some(row);
        host.pane.cursor = row;
        true
    }

    /// Rows take a finger's height once the finger is up, so none moves from under it.
    pub(crate) fn touched(&mut self, cx: &mut Context<Self>) {
        if !self.input.touch_rows {
            self.input.touch_rows = true;
            cx.notify();
        }
    }

    /// Before the lists' frames are prepared, as `sync_contents_rows` is.
    pub(crate) fn sync_touch_rows(&mut self, window: &Window) {
        let mouse = !window.last_input_was_touch() && !window.last_input_was_keyboard();
        self.input.touch_rows &= !mouse;
        let tall = self.input.touch_rows || phone(window);
        for host in self.panes.iter_mut().flatten() {
            let mut list = host.list.borrow_mut();
            if list.view.touch != tall {
                list.view.touch = tall;
                host.pane.set_row_height(list.file_metrics().row);
            }
        }
    }

    /// The way out of picking, over the pane that is in it.
    pub(crate) fn touch_picking_exit(
        &self,
        panes: &mut [Option<AnyElement>; 2],
        cx: &mut Context<Self>,
    ) {
        for (side, slot) in panes.iter_mut().enumerate() {
            if !self.touch_picking(side) {
                continue;
            }
            let Some(pane) = slot.take() else { continue };
            let theme = cx
                .try_global::<crate::palette::Theme>()
                .copied()
                .unwrap_or_default();
            let rule = theme.rule(theme.foreground, crate::list::HAIRLINE);
            let exit = div()
                .id(("touch-picking-exit", side))
                .occlude()
                .flex()
                .items_center()
                .h(px(ROW))
                .px(px(20.))
                .rounded(px(self.corner.min(ROW / 2.)))
                .border_1()
                .border_color(rule)
                .bg(theme.surface)
                .text_color(theme.foreground)
                .child(self.locale.catalog.tr("keys.action.clearSelection"))
                .on_click(cx.listener(move |shell, _, _, cx| {
                    shell.leave_touch_picking(side, cx);
                    cx.stop_propagation();
                }));
            *slot = Some(
                div()
                    .relative()
                    .size_full()
                    .child(pane)
                    .child(
                        div()
                            .absolute()
                            .bottom(px(12.))
                            .w_full()
                            .flex()
                            .justify_center()
                            .child(exit),
                    )
                    .into_any_element(),
            );
        }
    }
}

#[cfg(test)]
#[path = "touch_tests.rs"]
mod tests;
