//! 前台窗口追踪：`SetWinEventHook(EVENT_SYSTEM_FOREGROUND, WINEVENT_OUTOFCONTEXT)`。
//!
//! 回调里只 `PostMessage` 给主窗口，真正的处理在消息循环里做，避免重入。

use std::sync::atomic::{AtomicPtr, Ordering};

use windows_sys::Win32::Foundation::{HWND, LPARAM};
use windows_sys::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EVENT_SYSTEM_FOREGROUND, EnumChildWindows, GetWindowThreadProcessId, PostMessageW,
    WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
};
use windows_sys::core::BOOL;

use crate::appinfo::{file_name, process_path};

/// 前台变化通知（wParam = 前台 HWND）。
pub const WM_APP_FOREGROUND: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 1;

static TARGET: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(std::ptr::null_mut());

pub struct Hook(HWINEVENTHOOK);

impl Hook {
    pub fn install(target: HWND) -> Option<Hook> {
        TARGET.store(target, Ordering::Relaxed);
        let h = unsafe {
            SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                std::ptr::null_mut(),
                Some(on_event),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };
        (!h.is_null()).then_some(Hook(h))
    }
}

impl Drop for Hook {
    fn drop(&mut self) {
        unsafe { UnhookWinEvent(self.0) };
    }
}

unsafe extern "system" fn on_event(
    _hook: HWINEVENTHOOK,
    _event: u32,
    hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    let target = TARGET.load(Ordering::Relaxed);
    if !target.is_null() && !hwnd.is_null() {
        unsafe { PostMessageW(target, WM_APP_FOREGROUND, hwnd as usize, 0) };
    }
}

pub enum Target {
    /// 我们自己的窗口（托盘菜单），忽略
    Own,
    /// 前台进程的 exe 路径和进程 ID。UWP 用真正的应用进程匹配媒体会话。
    App(String, u32),
    /// UWP 外壳 `ApplicationFrameHost.exe` 里还没找到真正的 CoreWindow 进程（附带外壳路径作兜底）
    PendingUwp(String),
    /// 取不到（窗口已关闭、权限不足等）
    Unknown,
}

/// 窗口所属进程；取不到时返回 0。
pub fn window_pid(hwnd: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    pid
}

pub fn resolve(hwnd: HWND, own_pid: u32) -> Target {
    let pid = window_pid(hwnd);
    if pid == 0 {
        return Target::Unknown;
    }
    if pid == own_pid {
        return Target::Own;
    }
    let Some(path) = process_path(pid) else {
        return Target::Unknown;
    };
    if !file_name(&path).eq_ignore_ascii_case("ApplicationFrameHost.exe") {
        return Target::App(path, pid);
    }
    match uwp_child_pid(hwnd, pid).and_then(|child| process_path(child).map(|path| (path, child))) {
        Some((real, child)) => Target::App(real, child),
        None => Target::PendingUwp(path),
    }
}

/// 在 UWP 外壳窗口的子窗口里找属于别的进程的那个（Windows.UI.Core.CoreWindow）。
fn uwp_child_pid(hwnd: HWND, host_pid: u32) -> Option<u32> {
    let mut st = (host_pid, 0u32);
    unsafe { EnumChildWindows(hwnd, Some(enum_child), &mut st as *mut (u32, u32) as LPARAM) };
    (st.1 != 0).then_some(st.1)
}

unsafe extern "system" fn enum_child(hwnd: HWND, lp: LPARAM) -> BOOL {
    let st = unsafe { &mut *(lp as *mut (u32, u32)) };
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    if pid != 0 && pid != st.0 {
        st.1 = pid;
        return 0;
    }
    1
}
