//! 托盘图标与右键菜单（系统原生菜单）。
//!
//! 图标来自 exe 资源：101 = 日间，102 = 夜间（23:00–6:00）。Explorer 重启时（TaskbarCreated）重新添加。

use windows_sys::Win32::Foundation::{HWND, POINT};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION,
    NOTIFYICON_VERSION_4, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyIcon, DestroyMenu, GetSystemMetrics, HICON, HMENU,
    IMAGE_ICON, LR_DEFAULTCOLOR, LoadImageW, MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING,
    PostMessageW, SM_CXSMICON, SetForegroundWindow, SetMenuDefaultItem, TPM_BOTTOMALIGN,
    TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, WM_APP, WM_NULL,
};

use crate::win::{copy_wide, wide};

/// 托盘回调消息。
pub const WM_APP_TRAY: u32 = WM_APP + 2;
pub const NIN_SELECT: u32 = 0x400;
pub const NIN_KEYSELECT: u32 = 0x401;

pub const CMD_OPEN: usize = 1;
pub const CMD_TODAY: usize = 2;
pub const CMD_PAUSE_30: usize = 10;
pub const CMD_PAUSE_60: usize = 11;
pub const CMD_PAUSE_TOMORROW: usize = 12;
pub const CMD_RESUME: usize = 13;
pub const CMD_ELEVATE: usize = 20;
pub const CMD_QUIT: usize = 99;

const ICON_DAY: u16 = 101;
const ICON_NIGHT: u16 = 102;

pub struct Tray {
    hwnd: HWND,
    day: HICON,
    night: HICON,
    is_night: bool,
    tip: String,
}

impl Tray {
    pub fn new(hwnd: HWND) -> Self {
        let mut t = Tray {
            hwnd,
            day: std::ptr::null_mut(),
            night: std::ptr::null_mut(),
            is_night: false,
            tip: "Echo".into(),
        };
        t.load_icons();
        t
    }

    fn load_icons(&mut self) {
        self.destroy_icons();
        let size = unsafe { GetSystemMetrics(SM_CXSMICON) }.max(16);
        let load = |id: u16| unsafe {
            LoadImageW(
                GetModuleHandleW(std::ptr::null()),
                id as usize as *const u16,
                IMAGE_ICON,
                size,
                size,
                LR_DEFAULTCOLOR,
            )
        };
        self.day = load(ICON_DAY);
        self.night = load(ICON_NIGHT);
    }

    fn destroy_icons(&mut self) {
        for h in [&mut self.day, &mut self.night] {
            if !h.is_null() {
                unsafe { DestroyIcon(*h) };
                *h = std::ptr::null_mut();
            }
        }
    }

    fn data(&self) -> NOTIFYICONDATAW {
        let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = self.hwnd;
        nid.uID = 1;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        nid.uCallbackMessage = WM_APP_TRAY;
        nid.hIcon = if self.is_night && !self.night.is_null() {
            self.night
        } else {
            self.day
        };
        copy_wide(&mut nid.szTip, &self.tip);
        nid
    }

    /// 添加图标（启动时、TaskbarCreated 时）。
    pub fn add(&mut self) -> bool {
        self.load_icons();
        let mut nid = self.data();
        unsafe {
            let ok = Shell_NotifyIconW(NIM_ADD, &nid) != 0;
            nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            Shell_NotifyIconW(NIM_SETVERSION, &nid);
            ok
        }
    }

    pub fn remove(&mut self) {
        let nid = self.data();
        unsafe { Shell_NotifyIconW(NIM_DELETE, &nid) };
    }

    fn modify(&self) {
        let nid = self.data();
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) };
    }

    pub fn set_night(&mut self, night: bool) {
        if night != self.is_night {
            self.is_night = night;
            self.modify();
        }
    }

    pub fn set_tip(&mut self, tip: &str) {
        if tip != self.tip {
            self.tip = tip.to_string();
            self.modify();
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.destroy_icons();
    }
}

/// 菜单内容（由 daemon 状态生成，弹出时不借用 daemon）。
pub struct MenuModel {
    pub today: String,
    /// `Some(说明)` 表示暂停中
    pub paused: Option<String>,
    /// 当前是否以管理员身份运行
    pub elevated: bool,
}

/// 弹出右键菜单，返回选中的命令（0 = 取消）。TrackPopupMenu 会进入模态循环，调用方不能持有状态借用。
pub fn show_menu(hwnd: HWND, at: POINT, model: &MenuModel) -> usize {
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return 0;
        }
        let add = |m: HMENU, flags: u32, id: usize, text: &str| {
            let w = wide(text);
            AppendMenuW(m, flags, id, w.as_ptr());
        };
        add(menu, MF_STRING, CMD_OPEN, "打开 Echo");
        add(menu, MF_STRING | MF_GRAYED, CMD_TODAY, &model.today);
        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        let mut sub: HMENU = std::ptr::null_mut();
        match &model.paused {
            Some(info) => {
                add(menu, MF_STRING | MF_GRAYED, 0, info);
                add(menu, MF_STRING, CMD_RESUME, "继续记录");
            }
            None => {
                sub = CreatePopupMenu();
                add(sub, MF_STRING, CMD_PAUSE_30, "30 分钟");
                add(sub, MF_STRING, CMD_PAUSE_60, "1 小时");
                add(sub, MF_STRING, CMD_PAUSE_TOMORROW, "直到明天");
                add(menu, MF_STRING | MF_POPUP, sub as usize, "暂停记录");
            }
        }
        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        if model.elevated {
            add(menu, MF_STRING | MF_GRAYED, 0, "已以管理员身份运行");
        } else {
            add(menu, MF_STRING, CMD_ELEVATE, "以管理员身份重启");
        }
        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        add(menu, MF_STRING, CMD_QUIT, "退出");
        SetMenuDefaultItem(menu, CMD_OPEN as u32, 0);

        SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
            at.x,
            at.y,
            0,
            hwnd,
            std::ptr::null(),
        );
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu); // 会一并销毁子菜单
        let _ = sub;
        cmd.max(0) as usize
    }
}

/// 「3小时12分」「12分」。
pub fn format_duration(secs: i64) -> String {
    let mins = secs.max(0) / 60;
    let (h, m) = (mins / 60, mins % 60);
    if h > 0 {
        format!("{h}小时{m}分")
    } else {
        format!("{m}分")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_durations() {
        assert_eq!(format_duration(0), "0分");
        assert_eq!(format_duration(59), "0分");
        assert_eq!(format_duration(12 * 60 + 5), "12分");
        assert_eq!(format_duration(3 * 3600 + 12 * 60), "3小时12分");
        assert_eq!(format_duration(-5), "0分");
    }
}
