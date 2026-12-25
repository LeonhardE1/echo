//! EchoDaemon.exe：后台采集、托盘与提醒。
//!
//! 命令行：
//! - 无参数：启动（已有实例在运行时直接退出）；
//! - `--quit`：通过命名管道让正在运行的实例落盘并退出（最多等 5 秒），然后自己退出；
//! - `--replace`：先让正在运行的实例退出，再由本进程接管（用于以管理员身份重启）。
//!
//! 单线程：一个隐藏的普通顶层窗口（不用 HWND_MESSAGE，否则收不到 WM_POWERBROADCAST、TaskbarCreated 等广播）
//! + `MsgWaitForMultipleObjectsEx` 同时等窗口消息和命名管道事件。
#![windows_subsystem = "windows"]

mod app;
mod appinfo;
mod client;
mod counts;
mod dnd;
mod events;
mod foreground;
mod idle;
mod input;
mod keys;
mod maintenance;
mod pipe;
mod png;
mod recorder;
mod rituals;
mod scheduler;
mod security;
mod toast;
mod tray;
mod tz;
mod win;

use std::cell::RefCell;

use echo_core::config::Config;
use echo_core::model::SysEventKind;
use echo_core::{Db, paths};
use windows_sys::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, POINT, TRUE, WAIT_OBJECT_0, WPARAM,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{CreateMutexW, INFINITE};
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    ChangeWindowMessageFilterEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    MSG, MSGFLT_ALLOW, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW,
    PostQuitMessage, QS_ALLINPUT, RegisterClassW, RegisterWindowMessageW, TranslateMessage,
    WM_CONTEXTMENU, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_ENDSESSION, WM_INPUT, WM_POWERBROADCAST,
    WM_QUERYENDSESSION, WM_QUIT, WM_SETTINGCHANGE, WM_TIMECHANGE, WM_TIMER, WM_WTSSESSION_CHANGE,
    WNDCLASSW, WS_EX_TOOLWINDOW, WS_OVERLAPPED,
};

use crate::app::{Daemon, TIMER_TICK, TIMER_UWP};
use crate::win::wide;

thread_local! {
    static DAEMON: RefCell<Option<Daemon>> = const { RefCell::new(None) };
    static TASKBAR_CREATED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// 短暂借用 daemon 状态。重入（例如 TrackPopupMenu 的模态循环里又来了消息）时返回 `None`，绝不 panic。
fn with_daemon<R>(f: impl FnOnce(&mut Daemon) -> R) -> Option<R> {
    DAEMON.with(|c| {
        let mut g = c.try_borrow_mut().ok()?;
        let d = g.as_mut()?;
        d.before_event(win::now_unix());
        Some(f(d))
    })
}

fn main() {
    if let Ok(dir) = paths::logs_dir() {
        echo_core::log::init(&dir, "daemon");
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a.eq_ignore_ascii_case("--quit")) {
        std::process::exit(client::quit_running());
    }
    if let Some(i) = args
        .iter()
        .position(|a| a.eq_ignore_ascii_case("--replace"))
    {
        // UAC 也允许输入其他账户的凭据。只有原用户才能接管自己的记录。
        let same_user = args
            .get(i + 1)
            .is_some_and(|sid| security::current_user_sid().as_ref() == Some(sid));
        if !same_user || !security::is_elevated() || client::quit_running() != 0 {
            echo_core::log_warn!("管理员重启未能接管原实例");
            std::process::exit(1);
        }
    }
    std::process::exit(run());
}

fn run() -> i32 {
    let elevated = security::is_elevated();
    // 单实例：主线程一直持有这个 Mutex，`--quit` 靠它等待进程退出。
    // 提权运行时附带 Medium 完整性标签，保证标准权限的 `--quit` / 安装程序也能等待它退出。
    let mutex_sa = if elevated {
        security::SecurityAttrs::current_user_medium()
    } else {
        None
    };
    let mname = wide(echo_core::paths::instance_name(client::MUTEX_NAME));
    let mutex = win::OwnedHandle(unsafe {
        CreateMutexW(
            mutex_sa.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
            TRUE,
            mname.as_ptr(),
        )
    });
    if !mutex.is_valid() {
        echo_core::log_error!("创建单实例互斥锁失败：{}", std::io::Error::last_os_error());
        return 1;
    }
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        echo_core::log_info!("已有实例在运行，退出");
        return 0;
    }
    echo_core::log_info!(
        "EchoDaemon {} 启动（{}）",
        env!("CARGO_PKG_VERSION"),
        if elevated {
            "管理员权限"
        } else {
            "标准权限"
        }
    );
    unsafe {
        let aumid = wide("Echo.App");
        SetCurrentProcessExplicitAppUserModelID(aumid.as_ptr());
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    if let Err(e) = paths::ensure_dirs() {
        echo_core::log_error!("创建数据目录失败：{e}");
        return 1;
    }
    let (Ok(db_path), Ok(config_path)) = (paths::db_path(), paths::config_path()) else {
        return 1;
    };
    let config = Config::load_or_default(&config_path);
    let db = match Db::open(&db_path) {
        Ok(db) => db,
        Err(e) => {
            echo_core::log_error!("打开数据库失败：{e}");
            return 1;
        }
    };

    let Some(hwnd) = create_window() else {
        echo_core::log_error!("创建窗口失败");
        return 1;
    };
    DAEMON.with(|c| *c.borrow_mut() = Some(Daemon::new(hwnd, db, config, config_path)));
    with_daemon(|d| d.start());

    let handles = with_daemon(|d| d.pipe.as_ref().map(|p| p.handles()).unwrap_or_default())
        .unwrap_or_default();
    message_loop(&handles);

    with_daemon(|d| d.shutdown(SysEventKind::DaemonStop));
    unsafe { DestroyWindow(hwnd) };
    DAEMON.with(|c| c.borrow_mut().take());
    0
}

fn create_window() -> Option<HWND> {
    unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let class = wide("EchoDaemonWindow");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinst,
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);
        let title = wide("Echo Daemon");
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            return None;
        }
        let msg = RegisterWindowMessageW(wide("TaskbarCreated").as_ptr());
        TASKBAR_CREATED.with(|c| c.set(msg));
        // 以最高权限运行时，Explorer 的广播会被 UIPI 拦掉
        ChangeWindowMessageFilterEx(hwnd, msg, MSGFLT_ALLOW, std::ptr::null_mut());
        Some(hwnd)
    }
}

fn message_loop(handles: &[windows_sys::Win32::Foundation::HANDLE]) {
    let n = handles.len() as u32;
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    loop {
        let r = unsafe {
            MsgWaitForMultipleObjectsEx(
                n,
                handles.as_ptr(),
                INFINITE,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            )
        };
        if (WAIT_OBJECT_0..WAIT_OBJECT_0 + n).contains(&r) {
            with_daemon(|d| d.on_pipe_event((r - WAIT_OBJECT_0) as usize));
        }
        while unsafe { PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
            if msg.message == WM_QUIT {
                return;
            }
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_INPUT => {
            with_daemon(|d| {
                let Daemon { input, rec, tz, .. } = d;
                input.on_wm_input(lp, rec, tz, i64::from(d.config.record.idle_secs()));
            });
        }
        foreground::WM_APP_FOREGROUND => {
            with_daemon(|d| d.on_foreground(wp as HWND));
            return 0;
        }
        WM_TIMER => {
            match wp {
                TIMER_TICK => with_daemon(|d| d.tick()),
                TIMER_UWP => with_daemon(|d| d.on_uwp_retry()),
                _ => None,
            };
            return 0;
        }
        tray::WM_APP_TRAY => {
            on_tray(hwnd, wp, lp);
            return 0;
        }
        WM_WTSSESSION_CHANGE => {
            with_daemon(|d| d.on_session_change(wp as u32));
            return 0;
        }
        WM_POWERBROADCAST => {
            if wp as u32 == windows_sys::Win32::UI::WindowsAndMessaging::PBT_POWERSETTINGCHANGE {
                // SAFETY: 此消息的 lParam 由 Windows 提供，仅在回调期间读取。
                if let Some(off) = unsafe { events::display_off(lp) } {
                    with_daemon(|d| d.on_display(off));
                }
            } else {
                with_daemon(|d| d.on_power(wp as u32));
            }
            return TRUE as LRESULT;
        }
        WM_QUERYENDSESSION => {
            with_daemon(|d| {
                let now = win::now_unix();
                let cut = d.commit_point(now);
                d.flush(now, cut);
            });
            return TRUE as LRESULT;
        }
        WM_ENDSESSION => {
            if wp != 0 {
                with_daemon(|d| d.shutdown(SysEventKind::Shutdown));
                unsafe { PostQuitMessage(0) };
            }
            return 0;
        }
        WM_TIMECHANGE => {
            with_daemon(|d| d.on_time_change());
        }
        WM_SETTINGCHANGE | WM_DISPLAYCHANGE | WM_DPICHANGED => {
            with_daemon(|d| {
                d.input.invalidate_monitors();
                if msg == WM_SETTINGCHANGE {
                    d.on_time_change();
                }
            });
        }
        _ => {
            if msg != 0 && msg == TASKBAR_CREATED.with(|c| c.get()) {
                with_daemon(|d| d.tray.add());
                return 0;
            }
        }
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

/// 托盘回调（NOTIFYICON_VERSION_4：LOWORD(lParam) 是事件，wParam 是锚点坐标）。
fn on_tray(hwnd: HWND, wp: WPARAM, lp: LPARAM) {
    match (lp & 0xFFFF) as u32 {
        tray::NIN_SELECT | tray::NIN_KEYSELECT => events::open_echo(),
        WM_CONTEXTMENU => {
            let Some(model) = with_daemon(|d| d.menu_model()) else {
                return;
            };
            let at = POINT {
                x: (wp & 0xFFFF) as u16 as i16 as i32,
                y: ((wp >> 16) & 0xFFFF) as u16 as i16 as i32,
            };
            // 弹菜单期间不能借用 daemon（模态循环里还会处理 WM_INPUT、定时器）
            let cmd = tray::show_menu(hwnd, at, &model);
            // UAC 对话框会泵送窗口消息，避免重入时再次借用 daemon。
            if cmd == tray::CMD_ELEVATE {
                if !security::relaunch_elevated(hwnd) {
                    echo_core::log_info!("管理员重启已取消或失败");
                }
                return;
            }
            if cmd != 0 && with_daemon(|d| d.on_menu(cmd)) == Some(true) {
                unsafe { PostQuitMessage(0) };
            }
        }
        _ => {}
    }
}
