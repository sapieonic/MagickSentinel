//! Reads and presses the product's widget the way assistive technology would: through its
//! window's own controls.

use anyhow::{Context, Result};
use windows::core::{w, PWSTR};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, FindWindowW, GetClassNameW, IsWindowVisible, SendMessageTimeoutW, BM_CLICK,
    SMTO_ABORTIFHUNG, WM_GETTEXT,
};

pub struct Control {
    window: HWND,
    pub button: bool,
    /// Without the `&` that marks an access key.
    pub text: String,
}

unsafe fn send(window: HWND, message: u32, wparam: usize, lparam: isize) -> Result<()> {
    let sent = SendMessageTimeoutW(
        window,
        message,
        WPARAM(wparam),
        LPARAM(lparam),
        SMTO_ABORTIFHUNG,
        5_000,
        None,
    );
    anyhow::ensure!(sent.0 != 0 || message != BM_CLICK, "the widget did not answer");
    Ok(())
}

/// What the widget shows now, top to bottom.
pub fn controls() -> Result<Vec<Control>> {
    unsafe extern "system" fn add(window: HWND, list: LPARAM) -> BOOL {
        (*(list.0 as *mut Vec<HWND>)).push(window);
        true.into()
    }
    unsafe {
        let widget =
            FindWindowW(w!("MagickVoiceSentinelWidget"), None).context("there is no widget")?;
        let mut children: Vec<HWND> = Vec::new();
        let _ = EnumChildWindows(widget, Some(add), LPARAM(&mut children as *mut _ as isize));
        let mut out = Vec::new();
        for window in children {
            if !IsWindowVisible(window).as_bool() {
                continue;
            }
            let mut class = [0u16; 32];
            let n = GetClassNameW(window, &mut class) as usize;
            let mut text = [0u16; 1024];
            send(window, WM_GETTEXT, text.len(), text.as_mut_ptr() as isize)?;
            let text = PWSTR(text.as_mut_ptr()).to_string()?.replace('&', "");
            let button = String::from_utf16_lossy(&class[..n]).eq_ignore_ascii_case("button");
            out.push(Control { window, button, text });
        }
        Ok(out)
    }
}

pub fn click(button: &Control) -> Result<()> {
    unsafe { send(button.window, BM_CLICK, 0, 0) }
}
