//! Decides when the user's own mouse and keyboard take control back: always on Esc,
//! and on any other touch only if the `takeover` setting is on.
//! The platform's `hooks.rs` watches the input and reports every event here.

use crate::control::Control;
use crate::geom::Point;
use std::sync::atomic::Ordering::SeqCst;
use std::time::{Duration, Instant};

/// What `judge` says when Esc is meant for our window under the pointer and not for the work.
pub const HIDE: &str = "";

/// Points the mouse must travel within a moment to count. A nudged desk does not.
const TRAVEL: f64 = 40.0;
const MOMENT: Duration = Duration::from_millis(400);

#[derive(Clone, Copy, PartialEq)]
pub enum Touch {
    Move,
    Button,
    Key { escape: bool },
}

#[derive(Default)]
pub struct Hands {
    last: Option<(f64, f64, Instant)>,
    travelled: f64,
}

impl Hands {
    /// `ours` marks events the agent posted itself. Returns the reason to stop, if there is one.
    pub fn judge(&mut self, ctl: &Control, touch: Touch, ours: bool, p: Point) -> Option<&'static str> {
        if ours {
            // The agent moved the pointer, so distances start over from there.
            self.last = None;
            self.travelled = 0.0;
            return None;
        }
        if !ctl.busy.load(SeqCst) {
            if touch != (Touch::Key { escape: true }) {
                return None;
            }
            // A window of ours without the keyboard does not get the key itself.
            let window = ctl.is_ours(&p) && !ctl.panel_has_keyboard.load(SeqCst) && !ctl.just_stopped();
            return if ctl.waiting.load(SeqCst) { Some("Stopped.") } else { window.then_some(HIDE) };
        }
        if touch == (Touch::Key { escape: true }) {
            return Some("Stopped.");
        }
        if !ctl.takeover.load(SeqCst) {
            return None;
        }
        // While a question is open the user is expected to use the mouse, and before the first action there is nothing to take over.
        if ctl.confirming.load(SeqCst) || !ctl.acted.load(SeqCst) {
            return None;
        }
        match touch {
            Touch::Key { .. } => (!ctl.panel_has_keyboard.load(SeqCst)).then_some("You took over."),
            Touch::Move => {
                let now = Instant::now();
                match self.last {
                    Some((x, y, t)) if now - t < MOMENT => self.travelled += (p.x - x).hypot(p.y - y),
                    _ => self.travelled = 0.0,
                }
                self.last = Some((p.x, p.y, now));
                (self.travelled > TRAVEL).then_some("You took over.")
            }
            Touch::Button => {
                let on_panel = ctl.is_ours(&p);
                (!on_panel).then_some("You took over.")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geom::{Rect, Size};

    const KEY: Touch = Touch::Key { escape: false };
    const ESCAPE: Touch = Touch::Key { escape: true };

    fn at(x: f64) -> Point {
        Point::new(x, 100.0)
    }
    fn working() -> (Control, Hands) {
        let c = Control::new(|_| {});
        c.busy.store(true, SeqCst);
        c.acted.store(true, SeqCst);
        c.takeover.store(true, SeqCst);
        (c, Hands::default())
    }
    fn sweep(c: &Control, h: &mut Hands, ours: bool, step: f64) -> bool {
        (0..10).any(|i| h.judge(c, Touch::Move, ours, at(i as f64 * step)).is_some())
    }

    #[test]
    fn moving_the_mouse_takes_over() {
        let (c, mut h) = working();
        assert!(!sweep(&c, &mut h, false, 1.0), "a nudge must not count");
        let (c, mut h) = working();
        assert!(sweep(&c, &mut h, false, 20.0));
    }

    #[test]
    fn the_agents_own_events_do_not() {
        let (c, mut h) = working();
        assert!(!sweep(&c, &mut h, true, 200.0));
    }

    #[test]
    fn keys_and_clicks() {
        let (c, mut h) = working();
        assert!(h.judge(&c, KEY, false, at(0.0)).is_some());
        c.panel_has_keyboard.store(true, SeqCst);
        assert!(h.judge(&c, KEY, false, at(0.0)).is_none(), "typing to the agent is not a takeover");
        assert!(h.judge(&c, Touch::Button, false, at(5.0)).is_some());
        *c.panel_frame.lock().unwrap() = Some(Rect::new(&Point::new(0.0, 0.0), &Size::new(200.0, 200.0)));
        assert!(h.judge(&c, Touch::Button, false, at(5.0)).is_none());
    }

    #[test]
    fn escape_always_stops() {
        let (c, mut h) = working();
        c.acted.store(false, SeqCst);
        c.confirming.store(true, SeqCst);
        assert_eq!(h.judge(&c, ESCAPE, false, at(0.0)), Some("Stopped."));
        assert!(h.judge(&c, ESCAPE, true, at(0.0)).is_none(), "the agent may press Escape itself");
        c.busy.store(false, SeqCst);
        assert!(h.judge(&c, ESCAPE, false, at(0.0)).is_none(), "nothing to stop");
    }

    #[test]
    fn escape_also_counts_before_and_after_the_work() {
        let c = Control::new(|_| {});
        let mut h = Hands::default();
        c.waiting.store(true, SeqCst);
        assert_eq!(h.judge(&c, ESCAPE, false, at(0.0)), Some("Stopped."), "the provider is still starting");
        assert!(h.judge(&c, KEY, false, at(0.0)).is_none());
        c.waiting.store(false, SeqCst);
        // Afterwards it hides our window, but only the one that the user points at.
        *c.panel_frame.lock().unwrap() = Some(crate::geom::Rect::new(&at(0.0), &crate::geom::Size::new(10.0, 10.0)));
        assert_eq!(h.judge(&c, ESCAPE, false, at(5.0)), Some(HIDE));
        assert!(h.judge(&c, ESCAPE, false, at(50.0)).is_none() && h.judge(&c, ESCAPE, true, at(5.0)).is_none());
        c.panel_has_keyboard.store(true, SeqCst);
        assert!(h.judge(&c, ESCAPE, false, at(5.0)).is_none(), "it gets the key itself");
        c.panel_has_keyboard.store(false, SeqCst);
        c.note_stop();
        assert!(h.judge(&c, ESCAPE, false, at(5.0)).is_none(), "pressed twice to stop");
    }

    #[test]
    fn only_escape_stops_unless_takeover_is_on() {
        let (c, mut h) = working();
        c.takeover.store(false, SeqCst);
        assert!(!sweep(&c, &mut h, false, 200.0));
        assert!(h.judge(&c, KEY, false, at(0.0)).is_none());
        assert!(h.judge(&c, Touch::Button, false, at(5.0)).is_none());
        assert_eq!(h.judge(&c, ESCAPE, false, at(0.0)), Some("Stopped."));
    }

    #[test]
    fn nothing_counts_while_idle_or_asking() {
        let (c, mut h) = working();
        c.confirming.store(true, SeqCst);
        assert!(!sweep(&c, &mut h, false, 50.0));
        c.confirming.store(false, SeqCst);
        c.busy.store(false, SeqCst);
        assert!(!sweep(&c, &mut h, false, 50.0));
    }
}
