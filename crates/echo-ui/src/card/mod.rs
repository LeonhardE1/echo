//! 仪式卡片小窗：`Echo.exe --card <kind> [...]`（DESIGN 11.6）。
//!
//! - 独立进程，不占用主窗口的单实例 Mutex；同一时刻只允许一张卡片（`Local\Echo.UI.Card`）；
//! - 主显示器工作区右下角，从下方淡入上移，8 秒后自动收起，鼠标悬停时暂停计时；
//! - 主按钮收起卡片（欢迎卡片同时打开主窗口）；点击卡片其他区域打开主窗口；
//! - 打开主窗口 = 启动 `Echo.exe echo://open/<page>`（已运行时由它转发给已有实例，见 `crate::protocol`）。

pub mod content;
mod win;

use std::cell::Cell;
use std::ptr::null;
use std::rc::Rc;
use std::time::{Duration, Instant};

use echo_core::config::Config;
use echo_core::ipc::uri::EchoUri;
use slint::ComponentHandle;
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError};
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow};

use crate::window::wide;
use crate::{CardWindow, Theme, fonts, theme};

const MUTEX_NAME: &str = r"Local\Echo.UI.Card";
/// 自动收起前停留的时间
const STAY: Duration = Duration::from_secs(8);
const FADE_IN: Duration = Duration::from_millis(250);
const FADE_OUT: Duration = Duration::from_millis(200);
const FRAME: Duration = Duration::from_millis(15);

/// 命令行里有 `--card` 时运行卡片并返回退出码；否则返回 `None`。
pub fn run_if_requested() -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let pos = args.iter().position(|a| a == "--card")?;
    if let Ok(dir) = echo_core::paths::logs_dir() {
        echo_core::log::init(&dir, "card");
    }
    let Some(card_args) = content::CardArgs::parse(&args[pos + 1..]) else {
        echo_core::log_warn!("无法识别的卡片参数：{:?}", &args[pos + 1..]);
        return Some(2);
    };
    // 同一时刻只允许一张卡片
    let name = wide(&echo_core::paths::instance_name(MUTEX_NAME));
    // SAFETY: name 以 0 结尾
    let mutex = unsafe { CreateMutexW(null(), 0, name.as_ptr()) };
    // SAFETY: 紧跟在 CreateMutexW 之后读取
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        echo_core::log_info!("已有卡片在显示，跳过 {}", card_args.kind.as_arg());
        if !mutex.is_null() {
            // SAFETY: 句柄有效，只关闭一次
            unsafe { CloseHandle(mutex) };
        }
        return Some(0);
    }
    let code = match run(&card_args) {
        Ok(()) => 0,
        Err(e) => {
            echo_core::log_error!("卡片显示失败：{e}");
            1
        }
    };
    if !mutex.is_null() {
        // SAFETY: 同上
        unsafe { CloseHandle(mutex) };
    }
    Some(code)
}

fn run(args: &content::CardArgs) -> Result<(), slint::PlatformError> {
    let cfg = echo_core::paths::config_path()
        .map(|p| Config::load_or_default(&p))
        .unwrap_or_default();
    let db = echo_core::paths::db_path()
        .ok()
        .and_then(|p| echo_core::Db::open_readonly(&p).ok());
    let c = content::build(args, db.as_ref(), &cfg, now_unix(), &cfg.record.time_zone());
    drop(db);

    slint::BackendSelector::new()
        .with_winit_window_attributes_hook(win::prepare())
        .select()?;
    let family = fonts::register();

    let ui = CardWindow::new()?;
    let t = ui.global::<Theme>();
    t.set_font_family(family.into());
    t.set_accent_preset(cfg.appearance.accent.index() as i32);
    t.set_dark(theme::resolve_dark(cfg.appearance.theme));
    t.set_system_reduce_motion(theme::system_reduce_motion());
    let b = t.get_border();
    win::set_border_color((b.red(), b.green(), b.blue()));

    ui.set_pose(content::pose(c.illustration));
    ui.set_card_title(c.title.as_str().into());
    ui.set_body(c.body.as_str().into());
    ui.set_button_text(c.button.as_str().into());
    ui.set_link_text(c.link.as_str().into());

    let anim = Rc::new(Anim::new(t.get_reduce_motion()));
    {
        let a = anim.clone();
        let weak = ui.as_weak();
        win::on_hover(move |h| {
            a.hovered.set(h);
            if let Some(ui) = weak.upgrade() {
                ui.set_hovered(h);
            }
        });
    }
    let primary_page = c.primary_page.clone();
    let a = anim.clone();
    ui.on_primary(move || {
        if let Some(p) = &primary_page {
            open_page(p);
        }
        a.dismiss();
    });
    let (a, page) = (anim.clone(), c.link_page.clone());
    ui.on_link(move || {
        open_page(&page);
        a.dismiss();
    });
    let a = anim.clone();
    ui.on_dismiss(move || a.dismiss());
    let (a, page) = (anim.clone(), c.open_page.clone());
    ui.on_open_main(move || {
        open_page(&page);
        a.dismiss();
    });

    ui.show()?;
    let timer = slint::Timer::default();
    {
        let a = anim.clone();
        let weak = ui.as_weak();
        timer.start(slint::TimerMode::Repeated, FRAME, move || {
            if a.step()
                && let Some(ui) = weak.upgrade()
            {
                let _ = ui.hide();
            }
        });
    }
    slint::run_event_loop()?;
    Ok(())
}

/// 淡入 → 停留（悬停暂停）→ 淡出。
struct Anim {
    started: Instant,
    reduce_motion: bool,
    hovered: Cell<bool>,
    /// 已经停留的时间（不含悬停）
    shown: Cell<Duration>,
    last: Cell<Instant>,
    leaving: Cell<Option<Instant>>,
}

impl Anim {
    fn new(reduce_motion: bool) -> Self {
        let now = Instant::now();
        Anim {
            started: now,
            reduce_motion,
            hovered: Cell::new(false),
            shown: Cell::new(Duration::ZERO),
            last: Cell::new(now),
            leaving: Cell::new(None),
        }
    }

    fn dismiss(&self) {
        if self.leaving.get().is_none() {
            self.leaving.set(Some(Instant::now()));
        }
    }

    /// 推进一帧；动画结束（应该关闭窗口）时返回 true。
    fn step(&self) -> bool {
        let now = Instant::now();
        let dt = now - self.last.replace(now);
        let rise = |p: f64| if self.reduce_motion { 0.0 } else { 1.0 - p };
        if let Some(t0) = self.leaving.get() {
            let p = progress(now - t0, FADE_OUT);
            win::set_frame(1.0 - p, rise(1.0 - p) * 0.5);
            return p >= 1.0;
        }
        let p = ease(progress(now - self.started, FADE_IN));
        win::set_frame(p, rise(p));
        if p >= 1.0 && !self.hovered.get() {
            self.shown.set(self.shown.get() + dt);
            if self.shown.get() >= STAY {
                self.dismiss();
            }
        }
        false
    }
}

fn progress(elapsed: Duration, total: Duration) -> f64 {
    (elapsed.as_secs_f64() / total.as_secs_f64()).clamp(0.0, 1.0)
}

/// 近似 `cubic-bezier(0.2, 0, 0, 1)` 的减速曲线。
fn ease(t: f64) -> f64 {
    1.0 - (1.0 - t).powi(3)
}

/// 启动 `Echo.exe echo://open/<page>`（不等待）。
fn open_page(page: &str) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let uri = EchoUri::Open { page: page.into() }.to_uri();
    // 卡片刚收到点击，有权把前台让给新进程
    // SAFETY: 无参数副作用
    unsafe { AllowSetForegroundWindow(ASFW_ANY) };
    if let Err(e) = std::process::Command::new(exe).arg(uri).spawn() {
        echo_core::log_warn!("打开主窗口失败：{e}");
    }
}

use crate::clock::now_unix;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn easing_is_monotonic() {
        assert_eq!(ease(0.0), 0.0);
        assert_eq!(ease(1.0), 1.0);
        assert!(ease(0.5) > 0.5);
        assert_eq!(progress(Duration::from_secs(1), FADE_IN), 1.0);
    }
}
