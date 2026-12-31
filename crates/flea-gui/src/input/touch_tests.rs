//! A finger through GPUI's own recognizer, on the mounted window.
use super::ROW;
use crate::{
    backend::Backend,
    state::{tests::shell_with, Shell},
    window::startup::View,
};
use gpui::{
    point, px, size, Entity, Modifiers, MouseButton, Pixels, Point, TestAppContext, TouchEvent,
    TouchId, TouchPhase, VisualTestContext,
};
use std::time::Duration;

const HOLD: Duration = Duration::from_millis(550);

struct Rig {
    shell: Entity<Shell>,
    cx: VisualTestContext,
    fingers: u64,
}

impl Rig {
    fn new(cx: &mut TestAppContext, width: f32) -> Self {
        let (backend, _) = Backend::test_channel();
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let shell = shell_with(backend, cx);
            window.focus(&shell.focus, cx);
            shell
        });
        cx.simulate_resize(size(px(width), px(400.)));
        cx.run_until_parked_with_frame();
        Self {
            shell,
            cx,
            fingers: 0,
        }
    }

    fn row(&mut self, row: f32) -> Point<Pixels> {
        self.cx.run_until_parked_with_frame();
        self.shell.read_with(&self.cx, |shell, _| {
            let frame = shell.panes[0].as_ref().unwrap().input.frame.unwrap();
            let y = frame.row * (row + 0.5) - frame.scroll;
            point(frame.bounds.left() + px(60.), frame.bounds.top() + px(y))
        })
    }

    fn touch(&mut self, phase: TouchPhase, position: Point<Pixels>) {
        self.cx.simulate_event(TouchEvent {
            id: TouchId(self.fingers),
            phase,
            position,
            predicted_position: None,
            force: None,
            timestamp: None,
        });
        self.cx.run_until_parked();
    }

    fn down(&mut self, at: Point<Pixels>) {
        self.fingers += 1;
        self.touch(TouchPhase::Started, at);
    }

    fn tap(&mut self, row: f32) {
        let at = self.row(row);
        self.down(at);
        self.touch(TouchPhase::Ended, at);
    }

    fn hold(&mut self, row: f32) -> Point<Pixels> {
        let at = self.row(row);
        self.down(at);
        self.cx.advance_clock(HOLD);
        self.cx.run_until_parked();
        at
    }

    fn picked(&mut self) -> (bool, Vec<usize>) {
        self.shell.read_with(&self.cx, |shell, _| {
            let host = shell.panes[0].as_ref().unwrap();
            (host.input.selection.picking(), host.selected.clone())
        })
    }

    fn scroll_and_row(&mut self) -> (f32, f32) {
        self.cx.run_until_parked_with_frame();
        self.shell.read_with(&self.cx, |shell, _| {
            let pane = &shell.panes[0].as_ref().unwrap().pane;
            (pane.scroll_y, pane.row_height())
        })
    }
}

#[gpui::test]
fn a_swipe_scrolls_with_the_finger_and_selects_nothing(cx: &mut TestAppContext) {
    let mut rig = Rig::new(cx, 400.);
    let (_, before) = rig.picked();
    let from = rig.row(4.);
    rig.down(from);
    rig.touch(TouchPhase::Moved, from - point(px(0.), px(20.)));
    let (start, _) = rig.scroll_and_row();
    rig.touch(TouchPhase::Moved, from - point(px(0.), px(60.)));
    let (end, _) = rig.scroll_and_row();
    assert_eq!(
        end - start,
        40.,
        "content follows the finger pixel for pixel"
    );
    rig.shell.read_with(&rig.cx, |shell, _| {
        assert!(shell.panes[0].as_ref().unwrap().input.band.is_none());
    });
    assert_eq!(rig.picked(), (false, before));
}

#[gpui::test]
fn a_hold_picks_and_taps_then_toggle(cx: &mut TestAppContext) {
    let mut rig = Rig::new(cx, 400.);
    let at = rig.hold(1.);
    assert_eq!(
        rig.picked(),
        (true, vec![1]),
        "picked while the finger is still down"
    );
    rig.touch(TouchPhase::Ended, at);
    assert_eq!(rig.picked(), (true, vec![1]), "the lift is no tap");
    rig.tap(3.);
    assert_eq!(rig.picked(), (true, vec![1, 3]));
    rig.tap(3.);
    assert_eq!(
        rig.picked(),
        (true, vec![1]),
        "a quick second tap still toggles"
    );
    rig.tap(1.);
    assert_eq!(rig.picked(), (false, vec![]), "the last row out ends it");
}

#[gpui::test]
fn a_held_finger_picks_the_rows_it_passes_and_gives_them_back(cx: &mut TestAppContext) {
    let mut rig = Rig::new(cx, 400.);
    rig.hold(1.);
    let to = rig.row(4.);
    rig.touch(TouchPhase::Moved, to);
    assert_eq!(rig.picked(), (true, vec![1, 2, 3, 4]));
    let back = rig.row(2.);
    rig.touch(TouchPhase::Moved, back);
    assert_eq!(rig.picked(), (true, vec![1, 2]));
    rig.touch(TouchPhase::Ended, back);
    assert_eq!(rig.scroll_and_row().0, 0., "picking never scrolls");
}

#[gpui::test]
fn escape_and_the_button_both_leave(cx: &mut TestAppContext) {
    let mut rig = Rig::new(cx, 400.);
    let at = rig.hold(2.);
    rig.touch(TouchPhase::Ended, at);
    rig.cx.simulate_keystrokes("escape");
    assert_eq!(rig.picked(), (false, vec![]));

    let at = rig.hold(2.);
    rig.touch(TouchPhase::Ended, at);
    let exit = rig.shell.read_with(&rig.cx, |shell, _| {
        let bounds = shell.panes[0].as_ref().unwrap().input.frame.unwrap().bounds;
        point(bounds.center().x, bounds.bottom() - px(12. + ROW / 2.))
    });
    rig.cx.run_until_parked_with_frame();
    rig.down(exit);
    rig.touch(TouchPhase::Ended, exit);
    assert_eq!(rig.picked(), (false, vec![]));
}

#[gpui::test]
fn rows_grow_for_a_finger_and_shrink_for_a_mouse(cx: &mut TestAppContext) {
    let mut rig = Rig::new(cx, 900.);
    let (_, desk) = rig.scroll_and_row();
    assert!(desk < ROW);
    let at = rig.row(1.);
    rig.down(at);
    assert_eq!(
        rig.scroll_and_row().1,
        desk,
        "nothing moves under a finger that is down"
    );
    rig.touch(TouchPhase::Moved, at + point(px(0.), px(30.)));
    rig.touch(TouchPhase::Ended, at + point(px(0.), px(30.)));
    assert_eq!(rig.scroll_and_row().1, ROW);
    rig.cx.simulate_mouse_move(at, None, Modifiers::none());
    rig.shell.update(&mut rig.cx, |_, cx| cx.notify());
    assert_eq!(rig.scroll_and_row().1, desk);
    rig.cx.simulate_resize(size(px(400.), px(400.)));
    assert_eq!(
        rig.scroll_and_row().1,
        ROW,
        "a phone's width is a finger's window"
    );
}

#[gpui::test]
fn a_mouse_still_draws_its_band_and_ends_the_picking(cx: &mut TestAppContext) {
    let mut rig = Rig::new(cx, 900.);
    let at = rig.hold(2.);
    rig.touch(TouchPhase::Ended, at);
    let at = rig.row(0.);
    rig.cx.simulate_mouse_move(at, None, Modifiers::none());
    rig.cx
        .simulate_mouse_down(at, MouseButton::Left, Modifiers::none());
    rig.cx
        .simulate_mouse_up(at, MouseButton::Left, Modifiers::none());
    rig.cx.run_until_parked();
    assert_eq!(rig.picked(), (false, vec![0]));
}

#[gpui::test]
fn grid_holds_and_taps_the_same_way(cx: &mut TestAppContext) {
    let mut rig = Rig::new(cx, 400.);
    rig.shell.update(&mut rig.cx, |shell, _| {
        let pane = &mut shell.panes[0].as_mut().unwrap().pane;
        let mut rows = pane.held.rows.clone();
        for (at, row) in rows.iter_mut().enumerate() {
            row.name = format!("file-{at:03}.txt");
        }
        pane.held = std::rc::Rc::new(crate::list::pane::Held {
            listing: pane.held.listing,
            total: pane.held.total,
            start: 0,
            rows,
        });
    });
    rig.shell.update_in(&mut rig.cx, |shell, window, cx| {
        shell.set_view(View::Grid, window, cx)
    });
    rig.cx.run_until_parked_with_frame();
    let tile = |rig: &Rig, row: usize| {
        rig.shell.read_with(&rig.cx, |shell, _| {
            let host = shell.panes[0].as_ref().unwrap();
            let state = host.grid.as_ref().unwrap().state.borrow();
            let slot = state.drawn_row(row).unwrap().slot;
            let (x, y) = (slot.x + slot.width / 2., slot.y + slot.height / 2.);
            state.bounds.origin + point(px(x), px(y))
        })
    };
    let at = tile(&rig, 0);
    rig.down(at);
    rig.cx.advance_clock(HOLD);
    rig.cx.run_until_parked();
    rig.touch(TouchPhase::Ended, at);
    assert_eq!(rig.picked(), (true, vec![0]));
    let at = tile(&rig, 1);
    rig.down(at);
    rig.touch(TouchPhase::Ended, at);
    assert_eq!(rig.picked(), (true, vec![0, 1]));
}

#[gpui::test]
fn back_ends_the_picking_then_closes_only_a_phones_window(cx: &mut TestAppContext) {
    for (width, stays) in [(900., true), (400., false)] {
        let mut rig = Rig::new(cx, width);
        let at = rig.hold(2.);
        rig.touch(TouchPhase::Ended, at);
        let open = |rig: &Rig| {
            rig.shell.read_with(&rig.cx, |shell, _| {
                shell.lifecycle.phase() == crate::window::lifecycle::Phase::Open
            })
        };
        rig.cx.simulate_keystrokes("back");
        assert_eq!(rig.picked(), (false, vec![]));
        assert!(open(&rig), "the first Back only ends the picking");
        rig.cx.simulate_keystrokes("back");
        assert_eq!(open(&rig), stays);
    }
}
