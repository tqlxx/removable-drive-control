use std::ptr::null;
use std::thread;

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateMutexW, OpenEventW, OpenMutexW, OpenProcess, SetEvent, WaitForSingleObject,
    INFINITE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    FindWindowW, PostMessageW, SetForegroundWindow, ShowWindow, SW_HIDE, SW_RESTORE, SW_SHOW,
    SW_SHOWNA, WM_CLOSE,
};

use crate::drive::to_wide;

const SYNCHRONIZE: u32 = 0x0010_0000;
const EVENT_MODIFY_STATE: u32 = 0x0002;
pub const MAIN_WINDOW_TITLE: &str = "移动存储控制器";
const MUTEX_NAME: &str = r"Local\RemovableDriveControl_SingleInstance_Mutex";
const WAKE_EVENT_NAME: &str = r"Local\RemovableDriveControl_WakeEvent";

pub fn activate_existing_window() -> bool {
    let title_w = to_wide(MAIN_WINDOW_TITLE);
    unsafe {
        let hwnd = FindWindowW(null(), title_w.as_ptr());
        if hwnd.is_null() {
            return false;
        }
        ShowWindow(hwnd, SW_SHOW);
        ShowWindow(hwnd, SW_RESTORE);
        SetForegroundWindow(hwnd);
        true
    }
}

pub fn hide_main_window() {
    let title_w = to_wide(MAIN_WINDOW_TITLE);
    unsafe {
        let hwnd = FindWindowW(null(), title_w.as_ptr());
        if !hwnd.is_null() {
            ShowWindow(hwnd, SW_HIDE);
        }
    }
}

/// Wake a hidden window without stealing focus so Windows delivers WM_PAINT,
/// allowing eframe to process WM_CLOSE / App::update() and exit immediately.
pub fn wake_window_for_close() {
    let title_w = to_wide(MAIN_WINDOW_TITLE);
    unsafe {
        let hwnd = FindWindowW(null(), title_w.as_ptr());
        if !hwnd.is_null() {
            ShowWindow(hwnd, SW_SHOWNA);
            PostMessageW(hwnd, WM_CLOSE, 0, 0);
        }
    }
}

/// Signal the already-running instance via named auto-reset event so its own event loop
/// wakes up and synchronizes `winit`'s internal visibility state.
/// Falls back to direct `activate_existing_window()` if the event cannot be opened.
pub fn signal_existing_instance() -> bool {
    if signal_event_named(WAKE_EVENT_NAME) {
        true
    } else {
        activate_existing_window()
    }
}

fn signal_event_named(name: &str) -> bool {
    let name_w = to_wide(name);
    unsafe {
        let h = OpenEventW(EVENT_MODIFY_STATE, 0, name_w.as_ptr());
        if h.is_null() {
            return false;
        }
        let ok = SetEvent(h) != 0;
        CloseHandle(h);
        ok
    }
}

pub fn spawn_wake_listener(on_wake: impl Fn() + Send + 'static) {
    spawn_wake_listener_named(WAKE_EVENT_NAME, on_wake);
}

fn spawn_wake_listener_named(name: &str, on_wake: impl Fn() + Send + 'static) {
    let name_w = to_wide(name);
    let h = unsafe { CreateEventW(null(), 0, 0, name_w.as_ptr()) };
    if h.is_null() {
        return;
    }
    let raw_handle = h as usize;
    thread::spawn(move || {
        let handle = raw_handle as HANDLE;
        loop {
            let res = unsafe { WaitForSingleObject(handle, INFINITE) };
            if res == WAIT_OBJECT_0 {
                on_wake();
            } else {
                break;
            }
        }
        unsafe { CloseHandle(handle) };
    });
}

pub fn is_another_instance_running() -> bool {
    is_mutex_held(MUTEX_NAME)
}

fn is_mutex_held(name: &str) -> bool {
    let name_w = to_wide(name);
    unsafe {
        let h = OpenMutexW(SYNCHRONIZE, 0, name_w.as_ptr());
        if h.is_null() {
            false
        } else {
            CloseHandle(h);
            true
        }
    }
}

pub struct SingleInstanceGuard(HANDLE);

impl SingleInstanceGuard {
    pub fn acquire(wait_pid: Option<u32>) -> Option<Self> {
        if let Some(pid) = wait_pid {
            if pid != 0 && pid != std::process::id() {
                unsafe {
                    let h = OpenProcess(SYNCHRONIZE, 0, pid);
                    if !h.is_null() {
                        let res = WaitForSingleObject(h, 3000);
                        CloseHandle(h);
                        let _ = res == WAIT_OBJECT_0;
                    }
                }
            }
        }
        Self::acquire_named(MUTEX_NAME)
    }

    fn acquire_named(name: &str) -> Option<Self> {
        let name_w = to_wide(name);
        unsafe {
            let h = CreateMutexW(null(), 0, name_w.as_ptr());
            if h.is_null() {
                return None;
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                CloseHandle(h);
                return None;
            }
            Some(Self(h))
        }
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn test_single_instance_mutex_lifecycle() {
        let name = format!(
            r"Local\RemovableDriveControl_TestMutex_{}",
            std::process::id()
        );
        assert!(!is_mutex_held(&name));

        let guard1 = SingleInstanceGuard::acquire_named(&name);
        assert!(guard1.is_some(), "First mutex acquisition should succeed");
        assert!(is_mutex_held(&name), "Mutex should be reported as held");

        let guard2 = SingleInstanceGuard::acquire_named(&name);
        assert!(guard2.is_none(), "Second mutex acquisition must fail");

        drop(guard1);
        assert!(!is_mutex_held(&name), "Mutex should be released on drop");

        let guard3 = SingleInstanceGuard::acquire_named(&name);
        assert!(guard3.is_some(), "Re-acquiring after drop should succeed");
    }

    #[test]
    fn test_wake_event_signals_listener() {
        let name = format!(
            r"Local\RemovableDriveControl_TestWake_{}",
            std::process::id()
        );
        let (tx, rx) = mpsc::channel();
        spawn_wake_listener_named(&name, move || {
            let _ = tx.send(());
        });
        thread::sleep(Duration::from_millis(50));
        assert!(
            signal_event_named(&name),
            "Should successfully open and signal named wake event"
        );
        assert!(
            rx.recv_timeout(Duration::from_secs(2)).is_ok(),
            "Wake listener should receive signal"
        );
    }
}
