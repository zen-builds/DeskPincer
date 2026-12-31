//! The control panel's window, see `console.rs`. The page is drawn by WebView2, which comes with
//! Windows 11 and nearly every Windows 10.

use super::ui::{with_ui, Ui};
use super::{apps, paint};
use crate::geom::{Point, Rect, Size};
use crate::settings::Settings;
use crate::talk::Panel as _;
use anyhow::{Context, Result};
use raw_window_handle::{HandleError, HasWindowHandle, RawWindowHandle, Win32WindowHandle, WindowHandle};
use std::num::NonZeroIsize;
use std::path::PathBuf;
use std::sync::atomic::Ordering::SeqCst;
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_CAPTION_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE};
use windows::Win32::Graphics::Gdi::{CreateSolidBrush, HBRUSH};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::Shell::{FileOpenDialog, IFileOpenDialog, FOS_ALLOWMULTISELECT, FOS_FORCEFILESYSTEM, FOS_FORCESHOWHIDDEN, FOS_PICKFOLDERS, SIGDN_FILESYSPATH};
use windows::Win32::UI::WindowsAndMessaging::*;
use wry::{WebContext, WebView, WebViewBuilder};

pub struct Window {
    hwnd: HWND,
    page: WebView,
    /// Must stay alive for as long as the page.
    _context: WebContext,
}

struct Holder(HWND);

impl HasWindowHandle for Holder {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        let hwnd = NonZeroIsize::new(self.0 .0 as isize).ok_or(HandleError::Unavailable)?;
        // The window lives as long as the app.
        Ok(unsafe { WindowHandle::borrow_raw(RawWindowHandle::Win32(Win32WindowHandle::new(hwnd))) })
    }
}

impl Window {
    pub fn new(ui: &Ui, page: &str, tell: impl Fn(String) + 'static) -> Result<Self> {
        let color = if ui.is_dark() { [0x15, 0x1A, 0x1B] } else { [0xE8, 0xF1, 0xED] }.map(|v: u8| v as f64);
        unsafe {
            let module = GetModuleHandleW(None)?.into();
            let brush: HBRUSH = CreateSolidBrush(paint::rgb(color));
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(procedure),
                hInstance: module,
                lpszClassName: w!("DeskPincerConsole"),
                hIcon: ui.icon,
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                hbrBackground: brush,
                ..Default::default()
            });
            let scale = GetDpiForSystem().max(96) as f64 / 96.0;
            let mut area = RECT::default();
            let _ = SystemParametersInfoW(SPI_GETWORKAREA, 0, Some(&mut area as *mut _ as *mut _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
            let (width, height) = (((920.0 * scale) as i32).min(area.right - area.left), ((660.0 * scale) as i32).min(area.bottom - area.top));
            let (left, top) = (area.left + (area.right - area.left - width) / 2, area.top + (area.bottom - area.top - height) / 2);
            let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), w!("DeskPincerConsole"), w!("DeskPincer"), WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN, left, top, width, height, None, None, Some(module), None)?;
            let dark = ui.is_dark() as i32;
            let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const _, 4);
            // Only Windows 11 knows this one.
            let caption = paint::rgb(color);
            let _ = DwmSetWindowAttribute(hwnd, DWMWA_CAPTION_COLOR, &caption as *const _ as *const _, 4);
            if !super::developing() {
                let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            }
            let mut context = WebContext::new(Some(Settings::folder()?.join("webview")));
            let built = WebViewBuilder::new_with_web_context(&mut context)
                .with_html(page)
                .with_ipc_handler(move |r| tell(r.into_body()))
                // The page itself, and nothing else.
                .with_navigation_handler(|url| url.starts_with("about:") || url.starts_with("data:"))
                .build(&Holder(hwnd));
            match built {
                Ok(page) => Ok(Window { hwnd, page, _context: context }),
                Err(e) => {
                    let _ = DestroyWindow(hwnd);
                    Err(e).context("it needs the Microsoft Edge WebView2 Runtime")
                }
            }
        }
    }

    pub fn show(&self) {
        apps::remember_front();
        unsafe {
            let _ = ShowWindow(self.hwnd, if IsIconic(self.hwnd).as_bool() { SW_RESTORE } else { SW_SHOW });
        }
        apps::activate(self.hwnd);
        let _ = self.page.focus();
    }

    pub fn hide(&self) {
        let front = unsafe { GetForegroundWindow() } == self.hwnd;
        let _ = unsafe { ShowWindow(self.hwnd, SW_HIDE) };
        if let Some(h) = apps::front_hwnd().filter(|_| front) {
            apps::activate(h);
        }
        with_ui(publish);
    }

    pub fn is_visible(&self) -> bool {
        unsafe { IsWindowVisible(self.hwnd) }.as_bool()
    }

    pub fn run(&self, script: &str) {
        let _ = self.page.evaluate_script(script);
    }
}

fn publish(ui: &Ui) {
    let frame = ui.console().window().filter(|w| w.is_visible() && !unsafe { IsIconic(w.hwnd) }.as_bool()).map(|w| {
        let mut r = RECT::default();
        let _ = unsafe { GetWindowRect(w.hwnd, &mut r) };
        Rect::new(&Point::new(r.left as f64, r.top as f64), &Size::new((r.right - r.left) as f64, (r.bottom - r.top) as f64))
    });
    *ui.control().console_frame.lock().unwrap() = frame;
}

unsafe extern "system" fn procedure(hwnd: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match message {
        // It stays around for the next time.
        WM_CLOSE => {
            with_ui(crate::console::hide);
            return LRESULT(0);
        }
        WM_ACTIVATE => with_ui(|ui| {
            let active = wp.0 & 0xFFFF != WA_INACTIVE as usize;
            ui.control().panel_has_keyboard.store(active, SeqCst);
            if active {
                ui.console().window().map(|w| w.page.focus());
            }
        }),
        WM_WINDOWPOSCHANGED => with_ui(publish),
        WM_GETMINMAXINFO => {
            let scale = GetDpiForSystem().max(96) as i32;
            let info = &mut *(lp.0 as *mut MINMAXINFO);
            (info.ptMinTrackSize.x, info.ptMinTrackSize.y) = (780 * scale / 96, 560 * scale / 96);
            return LRESULT(0);
        }
        WM_DPICHANGED => {
            let r = &*(lp.0 as *const RECT);
            let _ = SetWindowPos(hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, message, wp, lp)
}

/// Asks the user for a folder, or several. Waits for the answer.
pub fn pick_folders(ui: &Ui, several: bool) -> Vec<PathBuf> {
    let pick = || unsafe {
        let ask: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        let more = if several { FOS_ALLOWMULTISELECT } else { FOS_FORCESHOWHIDDEN };
        ask.SetOptions(ask.GetOptions()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | more)?;
        // This fails if the user closes it, too.
        ask.Show(ui.console().window().map(|w| w.hwnd))?;
        let chosen = ask.GetResults()?;
        let mut paths = vec![];
        for n in 0..chosen.GetCount()? {
            let path = chosen.GetItemAt(n)?.GetDisplayName(SIGDN_FILESYSPATH)?;
            paths.extend(path.to_string().map(PathBuf::from));
            CoTaskMemFree(Some(path.0 as *const _));
        }
        windows::core::Result::Ok(paths)
    };
    pick().unwrap_or_default()
}

/// Windows has no permissions to grant.
pub fn missing() -> Vec<(usize, &'static str)> {
    vec![]
}

pub fn open_access(_: usize) {}
