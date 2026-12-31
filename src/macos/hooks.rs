//! Watches for the user's own mouse and keyboard, and reports it to `takeover.rs`.

use crate::control::Control;
use crate::takeover::{Hands, Touch};
use super::input::TAG;
use core_foundation::runloop::{kCFRunLoopCommonModes, kCFRunLoopDefaultMode, CFRunLoop};
use core_graphics::event::*;
use std::cell::RefCell;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How often to make sure that we still hear the keyboard.
const CHECK: Duration = Duration::from_secs(2);

/// Runs for the life of the app. `stop` gets the reason to show.
pub fn watch(ctl: Arc<Control>, stop: impl Fn(&str) + Send + 'static) {
    let (tx, rx) = std::sync::mpsc::channel::<&'static str>();
    // The system waits for the tap, so the stopping itself happens elsewhere.
    std::thread::spawn(move || {
        while let Ok(why) = rx.recv() {
            stop(why);
        }
    });
    std::thread::spawn(move || loop {
        // Without Accessibility access macOS may still hand out a tap, but a deaf one: it leaves out the keys,
        // for as long as the tap lives.
        if !super::ax::trusted() {
            std::thread::sleep(CHECK);
            continue;
        }
        let hands = RefCell::new(Hands::default());
        let ctl = ctl.clone();
        let tx = tx.clone();
        let tap = CGEventTap::new(
            CGEventTapLocation::Session,
            CGEventTapPlacement::HeadInsertEventTap,
            // One that only listens would need Input Monitoring too. This one lets everything through all the same.
            CGEventTapOptions::Default,
            vec![CGEventType::MouseMoved, CGEventType::LeftMouseDown, CGEventType::RightMouseDown, CGEventType::LeftMouseDragged, CGEventType::KeyDown],
            // The callback only ever runs on this thread's run loop.
            SendOnly(move |kind: CGEventType, event: &CGEvent| {
                if let Some(why) = judge(&ctl, &mut hands.borrow_mut(), kind, event) {
                    let _ = tx.send(why);
                }
            })
            .into_callback(),
        );
        let Ok(tap) = tap else {
            std::thread::sleep(CHECK);
            continue;
        };
        let source = tap.mach_port().create_runloop_source(0).expect("run loop source");
        CFRunLoop::get_current().add_source(&source, unsafe { kCFRunLoopCommonModes });
        tap.enable();
        let mut checked = Instant::now();
        loop {
            CFRunLoop::run_in_mode(unsafe { kCFRunLoopDefaultMode }, Duration::from_millis(500), false);
            // macOS switches a tap off if it was ever slow; turning it on again is harmless.
            tap.enable();
            if checked.elapsed() > CHECK {
                checked = Instant::now();
                if !hears_keys() {
                    // Such as after the permission was taken away and given back. Only a new one hears again.
                    break;
                }
            }
        }
        CFRunLoop::get_current().remove_source(&source, unsafe { kCFRunLoopCommonModes });
        drop(tap);
        std::thread::sleep(CHECK);
    });
}

/// Whether macOS really gives this process the keys, which only its own list tells.
fn hears_keys() -> bool {
    use objc2_core_graphics::{CGError, CGEventTapInformation, CGGetEventTapList};
    let mut count = 0;
    if unsafe { CGGetEventTapList(0, std::ptr::null_mut(), &mut count) } != CGError::Success {
        return true;
    }
    // Room for some that appear in between.
    let mut taps: Vec<CGEventTapInformation> = Vec::with_capacity(count as usize + 8);
    if unsafe { CGGetEventTapList(taps.capacity() as u32, taps.as_mut_ptr(), &mut count) } != CGError::Success {
        return true;
    }
    unsafe { taps.set_len((count as usize).min(taps.capacity())) };
    let me = std::process::id() as i32;
    taps.iter().any(|t| t.tappingProcess == me && t.enabled && t.eventsOfInterest & (1 << CGEventType::KeyDown as u64) != 0)
}

struct SendOnly<F>(F);
unsafe impl<F> Send for SendOnly<F> {}
impl<F: Fn(CGEventType, &CGEvent) + 'static> SendOnly<F> {
    fn call(&self, kind: CGEventType, event: &CGEvent) {
        (self.0)(kind, event)
    }
    fn into_callback(self) -> impl Fn(CGEventTapProxy, CGEventType, &CGEvent) -> CallbackResult + Send + 'static {
        move |_, kind, event| {
            self.call(kind, event);
            CallbackResult::Keep
        }
    }
}

fn judge(ctl: &Control, hands: &mut Hands, kind: CGEventType, event: &CGEvent) -> Option<&'static str> {
    let ours = event.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA) == TAG;
    let touch = match kind {
        CGEventType::KeyDown => Touch::Key { escape: event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE) == 53 },
        CGEventType::MouseMoved | CGEventType::LeftMouseDragged => Touch::Move,
        _ => Touch::Button,
    };
    hands.judge(ctl, touch, ours, event.location())
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
    use std::sync::atomic::Ordering::SeqCst;

    // These events are only built and judged, never posted.
    fn key(code: u16) -> CGEvent {
        CGEvent::new_keyboard_event(CGEventSource::new(CGEventSourceStateID::Private).unwrap(), code, true).unwrap()
    }

    #[test]
    fn events_are_translated() {
        let c = Control::new(|_| {});
        c.busy.store(true, SeqCst);
        c.acted.store(true, SeqCst);
        c.takeover.store(true, SeqCst);
        let mut h = Hands::default();
        let ours = key(0);
        ours.set_integer_value_field(EventField::EVENT_SOURCE_USER_DATA, TAG);
        assert!(judge(&c, &mut h, CGEventType::KeyDown, &ours).is_none());
        assert_eq!(judge(&c, &mut h, CGEventType::KeyDown, &key(0)), Some("You took over."));
        assert_eq!(judge(&c, &mut h, CGEventType::KeyDown, &key(53)), Some("Stopped."));
    }
}
