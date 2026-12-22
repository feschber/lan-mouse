//! Lets Windows ask the daemon to exit, e.g. when the installer replaces its
//! files. Windows does this by sending messages to the windows of a process, so
//! the daemon needs a (hidden) one.

use std::{io, sync::OnceLock, thread};

use tokio_util::sync::CancellationToken;
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, MSG, RegisterClassW,
            WINDOW_STYLE, WM_CLOSE, WM_ENDSESSION, WNDCLASSW,
        },
    },
    core::{self, w},
};

static CLOSE_REQUESTED: OnceLock<CancellationToken> = OnceLock::new();

/// Returns a token that is cancelled when Windows asks the process to exit.
pub(crate) fn listen() -> io::Result<CancellationToken> {
    let token = CLOSE_REQUESTED.get_or_init(CancellationToken::new).clone();
    thread::Builder::new()
        .name("close-request".into())
        .spawn(|| {
            if let Err(e) = run_window() {
                log::warn!("cannot receive requests to exit: {e}");
            }
        })?;
    Ok(token)
}

fn run_window() -> core::Result<()> {
    unsafe {
        let instance = GetModuleHandleW(None)?.into();
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: w!("lan-mouse-close-request"),
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 {
            return Err(core::Error::from_win32());
        }
        // Not a message-only window, these are not asked to close.
        CreateWindowExW(
            Default::default(),
            class.lpszClassName,
            w!("Lan Mouse daemon"),
            WINDOW_STYLE::default(),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )?;

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // WM_ENDSESSION is also sent if the session does not end after all
    if msg == WM_CLOSE || (msg == WM_ENDSESSION && wparam.0 != 0) {
        if let Some(token) = CLOSE_REQUESTED.get() {
            token.cancel();
        }
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}
