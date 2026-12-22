//! 事件处理：前台切换、锁屏 / 睡眠、暂停、配置重载、托盘菜单、管道请求。

use echo_core::config::Config;
use echo_core::daytime::{self, TimeZone};
use echo_core::ipc::{DaemonStatus, PROTOCOL_VERSION, PauseFor, Request, Response};
use echo_core::model::SysEventKind;
use echo_core::reminder::ritual::SessionEvent;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, KillTimer, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND,
    PBT_APMSUSPEND, PostQuitMessage, SetTimer, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
};

use crate::app::{Daemon, META_PAUSE, TIMER_UWP};
use crate::appinfo::{self, file_name};
use crate::foreground::{self, Target};
use crate::tray::{self, MenuModel, format_duration};
use crate::win::{now_unix, sibling_exe};

const UWP_RETRY_MS: u32 = 700;
const UWP_MAX_RETRIES: u32 = 3;

/// 仅解析本会话的显示器状态。0 关闭，1 开启，2 调暗。
///
/// # Safety
/// 非空 lp 必须是 PBT_POWERSETTINGCHANGE 消息中仍有效的 POWERBROADCAST_SETTING 指针。
pub unsafe fn display_off(lp: isize) -> Option<bool> {
    use windows_sys::Win32::System::{
        Power::POWERBROADCAST_SETTING, SystemServices::GUID_SESSION_DISPLAY_STATUS,
    };
    let p = lp as *const POWERBROADCAST_SETTING;
    if p.is_null() {
        return None;
    }
    let id = unsafe { (*p).PowerSetting };
    let want = GUID_SESSION_DISPLAY_STATUS;
    if (id.data1, id.data2, id.data3, id.data4) != (want.data1, want.data2, want.data3, want.data4)
        || unsafe { (*p).DataLength } != 4
    {
        return None;
    }
    let state = unsafe { std::ptr::addr_of!((*p).Data).cast::<u32>().read_unaligned() };
    match state {
        0 => Some(true),
        1 | 2 => Some(false),
        _ => None,
    }
}

impl Daemon {
    // ------------------------------------------------------------ 前台

    pub fn sync_foreground(&mut self) {
        self.on_foreground(unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow()
        });
    }

    pub fn on_foreground(&mut self, hwnd: HWND) {
        self.media_source = None;
        if !self.rec.is_recording() {
            self.stop_uwp_retry();
            return;
        }
        let now = now_unix();
        self.last_fg = hwnd;
        if hwnd.is_null() {
            self.stop_uwp_retry();
            self.fg_unresolved = false;
            self.rec.set_foreground(None, now);
            return;
        }
        match foreground::resolve(hwnd, self.own_pid) {
            Target::Own => {
                self.fg_unresolved = false;
            }
            Target::App(path, pid) => {
                self.stop_uwp_retry();
                if self.set_app_path(&path, now) {
                    if self.fg_unresolved {
                        echo_core::log_info!("前台窗口已恢复识别：{}", file_name(&path));
                        self.fg_unresolved = false;
                    }
                    self.media_source = Some(crate::idle::Source::new(pid, file_name(&path)));
                } else {
                    self.fg_unresolved = false;
                }
            }
            Target::PendingUwp(host) => {
                self.fg_unresolved = false;
                if self.uwp_retries < UWP_MAX_RETRIES {
                    self.uwp_retries += 1;
                    self.rec.set_foreground(None, now);
                    unsafe { SetTimer(self.hwnd, TIMER_UWP, UWP_RETRY_MS, None) };
                } else {
                    self.stop_uwp_retry();
                    self.set_app_path(&host, now);
                }
            }
            Target::Unknown => {
                self.stop_uwp_retry();
                if !self.fg_unresolved {
                    let pid = foreground::window_pid(hwnd);
                    echo_core::log_warn!(
                        "前台窗口无法识别（hwnd={:#x}, pid={pid}），进程路径查询失败，将每 5 秒重试",
                        hwnd as usize
                    );
                }
                self.fg_unresolved = true;
                self.rec.set_foreground(None, now);
            }
        }
    }

    pub fn on_uwp_retry(&mut self) {
        unsafe { KillTimer(self.hwnd, TIMER_UWP) };
        let hwnd = self.last_fg;
        if !hwnd.is_null() {
            self.on_foreground(hwnd);
        }
    }

    fn stop_uwp_retry(&mut self) {
        if self.uwp_retries > 0 {
            self.uwp_retries = 0;
            unsafe { KillTimer(self.hwnd, TIMER_UWP) };
        }
    }

    /// 全量进程表兜底只拿得到 exe 文件名（没有目录）。优先复用内存或数据库里同名的已登记
    /// 应用完整路径，避免因解析降级多出一条没有图标的重复记录；找不到再用文件名登记。
    fn normalize_bare_path(&self, path: &str) -> String {
        if path.contains(['\\', '/']) {
            return path.to_string();
        }
        if let Some((full, _)) = self
            .apps
            .iter()
            .find(|(k, _)| file_name(k).eq_ignore_ascii_case(path))
        {
            return full.clone();
        }
        if let Ok(apps) = self.db.apps()
            && let Some(app) = apps.iter().find(|a| a.exe_name.eq_ignore_ascii_case(path))
        {
            return app.exe_path.clone();
        }
        path.to_string()
    }

    fn set_app_path(&mut self, path: &str, now: i64) -> bool {
        let full = self.normalize_bare_path(path);
        let path = full.as_str();
        let name = file_name(path);
        // 锁屏界面不算使用某个应用
        if self.config.record.is_excluded(name) || name.eq_ignore_ascii_case("LockApp.exe") {
            self.rec.set_foreground(None, now);
            return false;
        }
        let key = path.to_lowercase();
        let id = match self.apps.get(&key) {
            Some(&id) => Some(id),
            None => {
                let id = match self.db.find_app(path) {
                    Ok(Some(id)) => Some(id),
                    _ => self.db.ensure_app(&appinfo::describe(path), now).ok(),
                };
                if let Some(id) = id {
                    self.apps.insert(key, id);
                } else {
                    echo_core::log_warn!("登记应用失败：{}", file_name(path));
                }
                id
            }
        };
        self.rec.set_foreground(id, now);
        id.is_some()
    }

    // ------------------------------------------------------------ 会话 / 电源

    pub fn on_session_change(&mut self, code: u32) {
        let now = now_unix();
        match code {
            WTS_SESSION_LOCK => {
                self.rec.push_event(SysEventKind::Lock, now);
                let cut = self.commit_point(now);
                self.rec.set_locked(true, cut);
                self.input.reset();
                self.flush(now, now);
                self.run_reminders(now);
                self.on_ritual_event(SessionEvent::Lock);
            }
            WTS_SESSION_UNLOCK => {
                self.rec.push_event(SysEventKind::Unlock, now);
                self.input.reset();
                self.rec.set_locked(false, now);
                self.sync_foreground();
                self.on_ritual_event(SessionEvent::Unlock);
                self.run_reminders(now);
            }
            _ => {}
        }
    }

    pub fn on_display(&mut self, off: bool) {
        let now = now_unix();
        let cut = if off { self.commit_point(now) } else { now };
        self.rec.set_display_off(off, cut);
        if off {
            self.input.reset();
            self.flush(now, now);
        } else {
            self.sync_foreground();
        }
    }

    pub fn on_power(&mut self, event: u32) {
        let now = now_unix();
        match event {
            PBT_APMSUSPEND if !self.rec.is_sleeping() => {
                self.rec.push_event(SysEventKind::Sleep, now);
                let cut = self.commit_point(now);
                self.rec.set_sleeping(true, cut);
                self.input.reset();
                self.flush(now, now);
            }
            PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND if self.rec.is_sleeping() => {
                self.rec.push_event(SysEventKind::Wake, now);
                self.input.reset();
                self.rec.set_sleeping(false, now);
                self.sync_foreground();
                // 唤醒后多半停在锁屏界面：那就等解锁时再判定早安，免得卡片藏在锁屏后面
                if !self.rec.is_locked() {
                    self.on_ritual_event(SessionEvent::Wake);
                }
            }
            _ => {}
        }
    }

    // ------------------------------------------------------------ 暂停 / 配置

    pub fn pause(&mut self, dur: PauseFor) {
        let now = now_unix();
        let until = match dur {
            PauseFor::Minutes(m) => now + m.max(1) as i64 * 60,
            PauseFor::UntilTomorrow => {
                let ds = self.config.day_start();
                daytime::day_range(daytime::logical_day(now, ds, &self.tz), ds, &self.tz).1
            }
        };
        self.paused_until = Some(until);
        let _ = self.db.meta_set(META_PAUSE, &until.to_string());
        self.rec.set_paused(true, now);
        self.input.reset();
        self.flush(now, now);
        self.refresh_tray(now);
        echo_core::log_info!("暂停记录到 {until}");
    }

    pub fn resume(&mut self, now: i64) {
        self.paused_until = None;
        let _ = self.db.meta_set(META_PAUSE, "");
        self.rec.set_paused(false, now);
        self.sync_foreground();
        self.refresh_tray(now);
        echo_core::log_info!("恢复记录");
    }

    pub fn sync_app_filter(&self) {
        if let Err(e) = echo_core::export::sync_excluded(self.db.conn(), &self.config.record) {
            echo_core::log_error!("同步应用统计名单失败：{e}");
        }
    }

    pub fn reload_config(&mut self) {
        let next = match Config::load(&self.config_path) {
            Ok(cfg) => cfg,
            Err(e) => {
                echo_core::log_warn!("配置读取失败，沿用当前记录规则：{e}");
                return;
            }
        };
        let filter_changed = !self.config.record.same_app_filter(&next.record);
        self.config = next;
        let fixed = self.config.record.time_zone().fixed;
        if fixed != self.tz.fixed {
            self.rec.invalidate_time();
            self.tz.fixed = fixed;
            self.tray.set_night(self.is_night(now_unix()));
        }
        if filter_changed {
            self.sync_app_filter();
            self.apps
                .retain(|path, _| !self.config.record.is_excluded(file_name(path)));
            self.rec.set_foreground(None, now_unix());
            self.input.reset();
        }
        self.rec.set_day_start(self.config.day_start());
        self.scheduler.on_config(&self.config);
        self.sync_foreground();
        self.refresh_tray(now_unix());
        echo_core::log_info!("已重新读取配置");
    }

    /// UI 删除全部数据之后：清空 app_id 缓存、未落盘数据和提醒状态，重新解析前台。
    pub fn data_reset(&mut self) {
        let now = now_unix();
        self.apps.clear();
        self.rec.reset_data(now);
        self.input.reset();
        // 提醒状态也随数据一起清零（暂停期间可能又写回了旧状态，所以不从库里读）
        self.scheduler = crate::scheduler::Scheduler::default();
        let _ = self.scheduler.state.save(self.db.conn());
        self.sync_foreground();
        self.refresh_tray(now);
        echo_core::log_info!("数据已重置，清空内存缓存");
    }

    pub fn on_time_change(&mut self) {
        self.tz.system.reload();
        self.rec.invalidate_time();
    }

    // ------------------------------------------------------------ 托盘

    pub fn menu_model(&self) -> MenuModel {
        let now = now_unix();
        let paused = self.paused_until.map(|u| {
            let local = u + self.tz.offset_at(u) as i64;
            let hour = local.rem_euclid(86_400) / 3600;
            let minute = local.rem_euclid(3600) / 60;
            let same_day = daytime::logical_day(u, self.config.day_start(), &self.tz)
                == daytime::logical_day(now, self.config.day_start(), &self.tz);
            let day = if same_day { "" } else { "明天 " };
            format!("已暂停，{day}{hour}:{minute:02} 恢复")
        });
        MenuModel {
            today: format!("今天 {}", format_duration(self.today_secs(now))),
            paused,
            elevated: crate::security::is_elevated(),
        }
    }

    /// 菜单命令；返回 `true` 表示要退出。
    pub fn on_menu(&mut self, cmd: usize) -> bool {
        match cmd {
            tray::CMD_OPEN => open_echo(),
            tray::CMD_PAUSE_30 => self.pause(PauseFor::Minutes(30)),
            tray::CMD_PAUSE_60 => self.pause(PauseFor::Minutes(60)),
            tray::CMD_PAUSE_TOMORROW => self.pause(PauseFor::UntilTomorrow),
            tray::CMD_RESUME => self.resume(now_unix()),
            tray::CMD_QUIT => {
                self.shutdown(SysEventKind::DaemonStop);
                // 「退出 Echo」：界面和仪式卡片也一起关掉
                close_ui_windows();
                return true;
            }
            _ => {}
        }
        false
    }

    // ------------------------------------------------------------ 管道

    /// 处理一条请求；返回响应和「回完是否退出」。
    pub fn handle_request(&mut self, req: Request) -> (Response, bool) {
        let now = now_unix();
        match req {
            Request::GetLiveDelta => (Response::LiveDelta(self.rec.live_delta(now)), false),
            Request::ReloadConfig => {
                self.reload_config();
                (Response::Ok, false)
            }
            Request::Pause { duration } => {
                self.pause(duration);
                (Response::Ok, false)
            }
            Request::Resume => {
                if self.paused_until.is_some() {
                    self.resume(now);
                }
                (Response::Ok, false)
            }
            Request::Quit => {
                self.shutdown(SysEventKind::DaemonStop);
                close_ui_windows();
                (Response::Ok, true)
            }
            Request::Snooze { kind, minutes } => {
                self.snooze(kind, minutes);
                (Response::Ok, false)
            }
            Request::DataReset => {
                self.data_reset();
                (Response::Ok, false)
            }
            Request::Status => (
                Response::Status(DaemonStatus {
                    version: env!("CARGO_PKG_VERSION").into(),
                    protocol: PROTOCOL_VERSION,
                    pid: self.own_pid,
                    started_at: self.started_at,
                    now,
                    paused_until: self.paused_until,
                    last_flush: self.last_flush,
                }),
                false,
            ),
        }
    }

    pub fn on_pipe_event(&mut self, i: usize) {
        let Some(pipe) = self.pipe.as_mut() else {
            return;
        };
        let Some((i, req)) = pipe.poll(i) else {
            return;
        };
        let (resp, quit) = match req {
            Ok(req) => self.handle_request(req),
            Err(message) => (Response::Error { message }, false),
        };
        if let Some(pipe) = self.pipe.as_mut() {
            if quit {
                pipe.reply_blocking(i, resp.to_line());
                unsafe { PostQuitMessage(0) };
            } else {
                pipe.reply(i, resp.to_line());
            }
        }
    }
}

/// 启动同目录的 Echo.exe（已在运行时它自己会激活已有窗口）。
/// 关闭同一安装目录下 Echo.exe 的主窗口和卡片窗口（发 WM_CLOSE，界面进程会正常保存并退出）。
pub fn close_ui_windows() {
    use windows_sys::Win32::Foundation::{LPARAM, TRUE};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClassNameW, GetWindowThreadProcessId, PostMessageW, WM_CLOSE,
    };

    const CLASSES: [&str; 2] = ["Echo.UI.Main", "Echo.UI.Card"];

    unsafe extern "system" fn each(hwnd: HWND, lp: LPARAM) -> windows_sys::core::BOOL {
        // SAFETY: lp 是下面传入的 &String，EnumWindows 返回前一直有效
        let ui_exe = unsafe { &*(lp as *const String) };
        let mut buf = [0u16; 64];
        // SAFETY: buf 长度如实传入
        let n = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
        let class = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
        if CLASSES.contains(&class.as_str()) {
            let mut pid = 0u32;
            // SAFETY: hwnd 来自 EnumWindows
            unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
            // 只关同一目录下的 Echo.exe（开发版和安装版互不影响）
            if appinfo::process_path(pid).is_some_and(|p| p.eq_ignore_ascii_case(ui_exe)) {
                // SAFETY: 异步投递，不等待对方
                unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
            }
        }
        TRUE
    }

    let Some(exe) = sibling_exe("Echo.exe") else {
        return;
    };
    let exe = exe.to_string_lossy().into_owned();
    // SAFETY: 回调只在 EnumWindows 期间使用 exe 的引用
    unsafe { EnumWindows(Some(each), (&raw const exe) as LPARAM) };
}

/// 后台检查更新：启动 `Echo.exe --update-check`（它自己按 update.json 节流、决定是否安装）。
pub fn spawn_update_check() {
    let Some(exe) = sibling_exe("Echo.exe").filter(|p| p.exists()) else {
        return;
    };
    match crate::security::spawn_ui(&exe, &["--update-check"]) {
        Ok(_) => echo_core::log_info!("已启动后台检查更新"),
        Err(e) => echo_core::log_warn!("启动检查更新失败：{e}"),
    }
}

pub fn open_echo() {
    let Some(exe) = sibling_exe("Echo.exe") else {
        return;
    };
    unsafe { AllowSetForegroundWindow(ASFW_ANY) };
    if let Err(e) = crate::security::spawn_ui(&exe, &[]) {
        echo_core::log_warn!("启动 Echo.exe 失败：{e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::SystemServices::GUID_SESSION_DISPLAY_STATUS;
    use windows_sys::core::GUID;

    #[test]
    fn display_events_validate_id_length_and_dim_state() {
        #[repr(C)]
        struct Setting {
            id: GUID,
            len: u32,
            data: u32,
        }
        let parse = |s: &Setting| unsafe { display_off(std::ptr::from_ref(s) as isize) };
        let mut setting = Setting {
            id: GUID_SESSION_DISPLAY_STATUS,
            len: 4,
            data: 0,
        };
        assert_eq!(parse(&setting), Some(true));
        for state in [1, 2] {
            setting.data = state;
            assert_eq!(parse(&setting), Some(false));
        }
        setting.len = 1;
        assert_eq!(parse(&setting), None);
        setting.len = 4;
        setting.id = GUID::default();
        assert_eq!(parse(&setting), None);
    }
}
