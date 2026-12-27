//! The two shortcuts that work in every app. Everything here runs on the UI's thread.

use crate::{talk, ui};
use anyhow::Result;
use global_hotkey::{hotkey::HotKey, GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use std::cell::RefCell;
use std::sync::atomic::{AtomicU32, Ordering::SeqCst};

#[derive(Clone, Copy, PartialEq)]
pub enum Shortcut {
    /// Opens or hides the panel you type in.
    Panel,
    /// Turns the microphone on or off.
    Voice,
}

struct Keys {
    /// Must stay alive for as long as the app runs.
    manager: GlobalHotKeyManager,
    now: [Option<HotKey>; 2],
}

thread_local! {
    static KEYS: RefCell<Option<Keys>> = const { RefCell::new(None) };
}

static VOICE: AtomicU32 = AtomicU32::new(0);

pub fn open() -> Result<()> {
    let manager = GlobalHotKeyManager::new()?;
    KEYS.with(|k| k.replace(Some(Keys { manager, now: [None; 2] })));
    GlobalHotKeyEvent::set_event_handler(Some(move |e: GlobalHotKeyEvent| {
        if e.state != HotKeyState::Pressed {
            return;
        }
        if VOICE.load(SeqCst) == e.id {
            return ui::on_ui(talk::press);
        }
        ui::toggle();
    }));
    Ok(())
}

fn parse(wanted: &str) -> Result<HotKey, String> {
    wanted.parse::<HotKey>().map_err(|e| format!("The shortcut {wanted} is not available ({e})."))
}

/// Uses this shortcut from now on. If it cannot be had, the old one stays.
pub fn assign(which: Shortcut, wanted: &str) -> Result<(), String> {
    let key = parse(wanted)?;
    KEYS.with(|keys| {
        let mut keys = keys.borrow_mut();
        let Some(keys) = keys.as_mut() else { return Ok(()) };
        let (this, other) = if which == Shortcut::Panel { (0, 1) } else { (1, 0) };
        if keys.now[this] == Some(key) {
            return Ok(());
        }
        if keys.now[other] == Some(key) {
            return Err("DeskPincer already uses that shortcut for something else.".into());
        }
        keys.manager.register(key).map_err(|e| format!("The shortcut {wanted} is not available ({e})."))?;
        if let Some(old) = keys.now[this].replace(key) {
            let _ = keys.manager.unregister(old);
        }
        if which == Shortcut::Voice {
            VOICE.store(key.id(), SeqCst);
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_the_control_panel_records_is_understood() {
        // The names are those that web pages use for keys.
        for keys in ["ctrl+alt+Space", "ctrl+alt+KeyV", "super+shift+Digit1", "alt+F5", "ctrl+Period", "ctrl+shift+ArrowUp"] {
            assert!(parse(keys).is_ok(), "{keys}");
        }
        assert!(parse("ctrl+Nonsense").is_err());
    }
}
