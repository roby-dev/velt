//! Makes a Windows shutdown, restart or sign-out close Velt like its close button does.
//! winit ignores `WM_ENDSESSION`, and Windows ends the process as soon as it is answered.

use std::sync::atomic::{AtomicIsize, Ordering};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, GetWindowLongPtrW, SetWindowLongPtrW, GWLP_WNDPROC, WM_CLOSE, WM_ENDSESSION,
    WNDPROC,
};

/// winit's window procedure. Velt has a single window per process.
static WINIT_PROC: AtomicIsize = AtomicIsize::new(0);

/// Hooks `hwnd`, a live winit window owned by the calling thread. Later calls do nothing.
pub fn close_on_session_end(hwnd: isize) {
    let hwnd = hwnd as HWND;
    // SAFETY: `hwnd` is a live window of this thread, so no message runs between the two calls,
    // and `forward` always finds the procedure stored here.
    unsafe {
        let original = GetWindowLongPtrW(hwnd, GWLP_WNDPROC);
        if original != 0
            && WINIT_PROC
                .compare_exchange(0, original, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        {
            SetWindowLongPtrW(hwnd, GWLP_WNDPROC, window_proc as *const () as isize);
        }
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // `w` is zero when another program cancelled the shutdown
    if msg == WM_ENDSESSION && w != 0 {
        forward(hwnd, WM_CLOSE, 0, 0);
        return 0;
    }
    forward(hwnd, msg, w, l)
}

unsafe fn forward(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: `WINIT_PROC` was read from this window before `window_proc` replaced it.
    let original: WNDPROC = std::mem::transmute(WINIT_PROC.load(Ordering::SeqCst));
    CallWindowProcW(original, hwnd, msg, w, l)
}
