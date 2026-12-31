//! The control panel's window, see `console.rs`.

use super::permissions::{Access, Pane, PANES};
use super::ui::{rect, Panel, Ui};
use anyhow::{anyhow, Result};
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{msg_send, MainThreadOnly};
use objc2_app_kit::*;
use objc2_foundation::*;
use raw_window_handle::{AppKitWindowHandle, HandleError, HasWindowHandle, RawWindowHandle, WindowHandle};
use std::path::PathBuf;
use std::ptr::NonNull;
use wry::{WebView, WebViewBuilder};

pub struct Window {
    panel: Retained<Panel>,
    page: WebView,
}

struct Holder(Retained<NSView>);

impl HasWindowHandle for Holder {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        let view = NonNull::from(&*self.0).cast();
        // The view lives as long as the window, which is as long as the app.
        Ok(unsafe { WindowHandle::borrow_raw(RawWindowHandle::AppKit(AppKitWindowHandle::new(view))) })
    }
}

/// The page's background, so that the title bar looks like a part of it.
fn frame_color() -> Retained<NSColor> {
    let pick = RcBlock::new(|look: NonNull<NSAppearance>| {
        let dark = unsafe { look.as_ref() }.name().to_string().contains("Dark");
        let [r, g, b] = if dark { [0x15, 0x1A, 0x1B] } else { [0xE8, 0xF1, 0xED] }.map(|v: u8| v as f64 / 255.0);
        let color = NSColor::colorWithSRGBRed_green_blue_alpha(r, g, b, 1.0);
        NonNull::new(Retained::autorelease_ptr(color)).expect("a color")
    });
    unsafe { NSColor::colorWithName_dynamicProvider(None, &pick) }
}

impl Window {
    pub fn new(ui: &Ui, page: &str, tell: impl Fn(String) + 'static) -> Result<Self> {
        let mtm = ui.mtm;
        // Like the small panel, it leaves the app you were in at the front, where the AI goes on working.
        let style = NSWindowStyleMask::Titled | NSWindowStyleMask::Closable | NSWindowStyleMask::Resizable | NSWindowStyleMask::NonactivatingPanel;
        let panel: Retained<Panel> = unsafe {
            msg_send![Panel::alloc(mtm), initWithContentRect: rect(0.0, 0.0, 900.0, 620.0), styleMask: style, backing: NSBackingStoreType::Buffered, defer: false]
        };
        unsafe { panel.setReleasedWhenClosed(false) };
        panel.setTitle(ns_string!("DeskPincer"));
        panel.setTitleVisibility(NSWindowTitleVisibility::Hidden);
        panel.setTitlebarAppearsTransparent(true);
        panel.setBackgroundColor(Some(&frame_color()));
        panel.setLevel(NSFloatingWindowLevel);
        panel.setHidesOnDeactivate(false);
        panel.setCollectionBehavior(NSWindowCollectionBehavior::MoveToActiveSpace | NSWindowCollectionBehavior::FullScreenAuxiliary);
        panel.setContentMinSize(NSSize::new(760.0, 520.0));
        panel.setDelegate(Some(ProtocolObject::from_ref(&*ui.controller)));
        panel.center();
        let holder = Holder(panel.contentView().ok_or_else(|| anyhow!("no view"))?);
        let page = WebViewBuilder::new()
            .with_html(page)
            .with_transparent(true)
            .with_accept_first_mouse(true)
            .with_ipc_handler(move |r| tell(r.into_body()))
            // The page itself, and nothing else.
            .with_navigation_handler(|url| url.starts_with("about:") || url.starts_with("data:"))
            .build(&holder)?;
        Ok(Window { panel, page })
    }

    pub fn show(&self) {
        self.panel.makeKeyAndOrderFront(None);
        self.panel.orderFrontRegardless();
        let _ = self.page.focus();
        super::ui::publish_frames();
    }

    pub fn hide(&self) {
        self.panel.orderOut(None);
        super::ui::publish_frames();
    }

    pub fn is_visible(&self) -> bool {
        self.panel.isVisible()
    }

    pub fn frame(&self) -> Option<NSRect> {
        self.is_visible().then(|| self.panel.frame())
    }

    /// Passes Esc on to the page if it does not have the keyboard. Returns whether that was so.
    pub fn escape(&self, first: Option<&NSView>) -> bool {
        use wry::WebViewExtMacOS;
        let page = self.page.webview();
        let page: &NSView = &page;
        let has_it = first.is_some_and(|v| v.isDescendantOf(page));
        if !has_it {
            self.run("dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', code: 'Escape' }))");
        }
        !has_it
    }

    pub fn run(&self, script: &str) {
        let _ = self.page.evaluate_script(script);
    }
}

/// Asks the user for a folder, or several. Waits for the answer.
pub fn pick_folders(ui: &Ui, several: bool) -> Vec<PathBuf> {
    let ask = NSOpenPanel::openPanel(ui.mtm);
    ask.setCanChooseDirectories(true);
    ask.setCanChooseFiles(false);
    ask.setAllowsMultipleSelection(several);
    // Other programs keep their skills in hidden folders, such as .claude.
    ask.setShowsHiddenFiles(!several);
    // Without a Dock icon, the app does not come to the front by itself.
    NSApplication::sharedApplication(ui.mtm).activate();
    if ask.runModal() != NSModalResponseOK {
        return vec![];
    }
    ask.URLs().iter().filter_map(|u| u.path()).map(|p| PathBuf::from(p.to_string())).collect()
}

/// What macOS does not let us do yet, with the position to give to `open_access`.
pub fn missing() -> Vec<(usize, &'static str)> {
    let name = |p: &Pane| match p {
        Pane::Control => "Accessibility, to click and type",
        Pane::See => "Screen Recording, to see the screen",
        Pane::Microphone => "Microphone",
    };
    Access::here().missing().iter().filter_map(|p| Some((PANES.iter().position(|q| q == p)?, name(p)))).collect()
}

pub fn open_access(n: usize) {
    if let Some(pane) = PANES.get(n) {
        pane.open();
    }
}
