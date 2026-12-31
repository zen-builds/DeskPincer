//! Which app is in front or under a point, and opening apps, links and menu items.

use super::ax::{self, El};
use anyhow::{anyhow, bail, Result};
use crate::geom::center;
use core_graphics::geometry::{CGPoint, CGRect};
use objc2_app_kit::{NSRunningApplication, NSWorkspace};
use std::process::Command;

pub struct App {
    pub pid: i32,
    pub name: String,
    pub bundle: String,
    /// Only Windows has programs that are out of reach because they run as administrator.
    pub elevated: bool,
}

impl App {
    fn describe(app: &NSRunningApplication) -> App {
        App {
            pid: app.processIdentifier(),
            name: app.localizedName().map(|s| s.to_string()).unwrap_or_default(),
            bundle: app.bundleIdentifier().map(|s| s.to_string()).unwrap_or_default(),
            elevated: false,
        }
    }

    pub fn window(&self) -> Option<El> {
        let app = El::app(self.pid);
        app.el("AXFocusedWindow").or_else(|| app.el("AXMainWindow")).or_else(|| app.els("AXWindows").into_iter().next())
    }

    pub fn title(&self) -> String {
        self.window().and_then(|w| w.title()).unwrap_or_default()
    }

    /// Open menus and lists that are not part of the window. macOS reports them inside it.
    pub fn popups(&self) -> Vec<El> {
        vec![]
    }

    /// Where menus, panels and dialogs are that lie over the app's window, also those another process shows for it.
    pub fn over(&self, window: CGRect) -> Vec<CGRect> {
        let near = |a: f64, b: f64| (a - b).abs() < 3.0;
        let mut found = vec![];
        for w in windows() {
            let (a, b) = (w.bounds, window);
            if w.pid == self.pid && w.layer == 0 && near(a.origin.x, b.origin.x) && near(a.origin.y, b.origin.y) && near(a.size.width, b.size.width) && near(a.size.height, b.size.height) {
                return found;
            }
            // 24 and 25 are the menu bar and the icons in it, 101 an open menu.
            let own = w.pid == self.pid && (0..=101).contains(&w.layer) && !(24..=25).contains(&w.layer);
            if own || ((0..20).contains(&w.layer) && window.contains(&center(w.bounds))) {
                found.push(w.bounds);
            }
        }
        // It is not in the list, so there is no telling what is above it.
        vec![]
    }

    pub fn focused(&self) -> Option<El> {
        El::app(self.pid).el("AXFocusedUIElement")
    }

    /// Electron apps only build their accessibility tree when asked.
    pub fn wake(&self) {
        El::app(self.pid).set_flag("AXManualAccessibility", true);
    }

    /// Checks a menu path before the user is asked about it.
    pub fn check_menu(&self, path: &[String]) -> Result<()> {
        ax::find_menu(&El::app(self.pid), path).map(|_| ()).map_err(|e| anyhow!(e))
    }

    pub fn choose_menu(&self, path: &[String]) -> Result<()> {
        let item = ax::find_menu(&El::app(self.pid), path).map_err(|e| anyhow!(e))?;
        // Items that open a dialog report failure because they never return in time.
        item.press();
        Ok(())
    }
}

pub fn front() -> Result<App> {
    let app = NSWorkspace::sharedWorkspace().frontmostApplication().ok_or_else(|| anyhow!("No app is in front"))?;
    Ok(App::describe(&app))
}

/// The app and element a click at this point would reach, other than our own windows.
pub fn at(p: CGPoint) -> Result<(App, Option<El>)> {
    let me = std::process::id() as i32;
    let direct = El::everything().at(p.x, p.y).and_then(|el| Some((el.pid()?, el))).filter(|(pid, _)| *pid != me);
    let (pid, hit) = match direct {
        Some((pid, el)) => (pid, Some(el)),
        // Our own panel is on top, or that spot has no accessible element.
        None => {
            let pid = window_owner(p).ok_or_else(|| anyhow!("Nothing is at that point"))?;
            (pid, El::app(pid).at(p.x, p.y))
        }
    };
    let app = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
        .map(|a| App::describe(&a))
        .unwrap_or(App { pid, name: "another program".into(), bundle: String::new(), elevated: false });
    Ok((app, hit))
}

/// An app that was asked to open and may not have come to the front yet.
pub struct Opening(String);

impl Opening {
    pub fn ready(&self) -> Result<bool> {
        let f = front()?;
        Ok(f.name.to_lowercase().contains(&self.0) && f.window().is_some())
    }
}

pub fn open_app(name: &str) -> Result<Opening> {
    let out = Command::new("/usr/bin/open").arg("-a").arg(name).output()?;
    if !out.status.success() {
        bail!("There is no app called {name:?}.");
    }
    Ok(Opening(name.to_lowercase()))
}

pub fn open_url(url: &str) -> Result<()> {
    if !Command::new("/usr/bin/open").arg(url).status()?.success() {
        bail!("macOS could not open that link.");
    }
    Ok(())
}

/// Shows a file in its folder.
pub fn reveal(path: &std::path::Path) -> Result<()> {
    if !Command::new("/usr/bin/open").arg("-R").arg(path).status()?.success() {
        bail!("Finder could not show that file.");
    }
    Ok(())
}

struct Shown {
    pid: i32,
    layer: i64,
    bounds: CGRect,
}

/// The visible windows of other programs from front to back, from the window server's own list.
fn windows() -> Vec<Shown> {
    use core_foundation::base::{CFType, TCFType};
    use core_foundation::dictionary::CFDictionary;
    use core_foundation::number::CFNumber;
    use core_foundation::string::CFString;
    use core_graphics::window::*;
    let Some(list) = copy_window_info(kCGWindowListOptionOnScreenOnly, kCGNullWindowID) else { return vec![] };
    let mut found = vec![];
    let me = std::process::id() as i32;
    for raw in list.iter() {
        let info: CFDictionary<CFString, CFType> = unsafe { CFDictionary::wrap_under_get_rule(*raw as _) };
        let number = |key| {
            let key = unsafe { CFString::wrap_under_get_rule(key) };
            info.find(&key).and_then(|v| v.downcast::<CFNumber>()).and_then(|n| n.to_f64())
        };
        let (Some(pid), Some(alpha)) = (unsafe { number(kCGWindowOwnerPID) }, unsafe { number(kCGWindowAlpha) }) else { continue };
        if pid as i32 == me || alpha <= 0.01 {
            continue;
        }
        let key = unsafe { CFString::wrap_under_get_rule(kCGWindowBounds) };
        let Some(bounds) = info.find(&key).and_then(|v| v.downcast::<CFDictionary>()) else { continue };
        let Some(r) = CGRect::from_dict_representation(&bounds) else { continue };
        let layer = unsafe { number(kCGWindowLayer) }.unwrap_or(0.0) as i64;
        // The Dock always keeps an invisible window over the whole display.
        if layer == 20 && r.size.height > 400.0 && r.size.width > 400.0 {
            continue;
        }
        found.push(Shown { pid: pid as i32, layer, bounds: r });
    }
    found
}

/// The process whose window is on top at this point.
fn window_owner(p: CGPoint) -> Option<i32> {
    windows().into_iter().find(|w| w.bounds.contains(&p)).map(|w| w.pid)
}
