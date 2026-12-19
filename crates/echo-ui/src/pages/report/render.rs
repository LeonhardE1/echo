//! 离屏出图（docs/spikes.md S5）：
//!
//! ```text
//! Echo.exe --render-report <week|month|year> <期间> <out.png> [--dark] [--accent <预设>] [--index <序号> | --long]
//! ```
//!
//! `slint::platform::set_platform` 每个进程只能调一次、且必须在创建任何窗口之前，而主界面已经用了 winit
//! 后端，所以出图放在单独的子进程里：自定义 Platform 返回 `MinimalSoftwareWindow`，注册同样的字体，
//! 用和界面同一套卡片组件（`ReportRenderWindow`）按 2 倍缩放渲染，`take_snapshot()` 后编码成 PNG。
//! 退出码：0 成功，1 参数错误，2 没有数据，3 渲染 / 写文件失败。

use std::ffi::OsString;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use echo_core::config::{AccentPreset, Config};
use echo_core::daytime;
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, LogicalSize, ModelRc, VecModel};

use super::period::ReportPeriod;
use super::{cards, data};
use crate::{ReportLongRenderWindow, ReportRenderWindow, Theme};

pub const FLAG: &str = "--render-report";
/// 导出图片相对界面逻辑像素的倍数
const SCALE: f32 = 2.0;
/// 卡片尺寸和四周留白（与 pages/report.slint 的 `ReportRenderWindow` 一致）
const CARD_W: f32 = 360.0;
const CARD_H: f32 = 640.0;
const GAP: f32 = 24.0;
/// 长图：内容宽 440（像手机屏幕）+ 两侧各 28 的留白，按 2.5 倍出图 ≈ 1240px 宽
const LONG_W: f32 = 440.0 + 2.0 * 28.0;
const LONG_SCALE: f32 = 2.5;

#[derive(Debug, Clone, PartialEq)]
pub struct RenderArgs {
    pub period: ReportPeriod,
    pub out: PathBuf,
    pub dark: bool,
    pub accent: AccentPreset,
    /// 只渲染第几张（从 0 开始）；`None` = 整组拼成长图
    pub card: Option<usize>,
    /// 渲染长图版整页（忽略 `card`）
    pub long: bool,
}

impl RenderArgs {
    /// 解析 `--render-report` 之后的参数。
    pub fn parse(args: &[OsString]) -> Result<Self, String> {
        let s = |i: usize| args.get(i).and_then(|a| a.to_str()).unwrap_or_default();
        let period = ReportPeriod::parse(s(0), s(1))
            .ok_or_else(|| format!("无法识别的报告期间：{} {}", s(0), s(1)))?;
        let out = PathBuf::from(args.get(2).ok_or("缺少输出路径")?);
        let mut r = RenderArgs {
            period,
            out,
            dark: false,
            accent: AccentPreset::default(),
            card: None,
            long: false,
        };
        let mut i = 3;
        while i < args.len() {
            match s(i) {
                "--dark" => r.dark = true,
                "--accent" => {
                    i += 1;
                    r.accent = AccentPreset::parse(s(i)).ok_or("无法识别的强调色")?;
                }
                "--index" => {
                    i += 1;
                    r.card = Some(s(i).parse().map_err(|_| "无法识别的卡片序号")?);
                }
                "--long" => r.long = true,
                other => return Err(format!("未知参数：{other}")),
            }
            i += 1;
        }
        Ok(r)
    }

    /// 生成子进程的命令行参数（含 `--render-report`）。
    pub fn to_args(&self) -> Vec<OsString> {
        let mut v: Vec<OsString> = vec![
            FLAG.into(),
            self.period.kind_arg().into(),
            self.period.arg().into(),
            self.out.clone().into_os_string(),
        ];
        if self.dark {
            v.push("--dark".into());
        }
        v.push("--accent".into());
        v.push(self.accent.as_str().into());
        if self.long {
            v.push("--long".into());
        } else if let Some(c) = self.card {
            v.push("--index".into());
            v.push(c.to_string().into());
        }
        v
    }
}

/// 命令行是 `--render-report ...` 时出图并返回退出码；否则返回 `None`（正常启动界面）。
pub fn run_if_requested() -> Option<i32> {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if args.first().is_none_or(|a| a != FLAG) {
        return None;
    }
    if let Ok(dir) = echo_core::paths::logs_dir() {
        echo_core::log::init(&dir, "render");
    }
    let code = match RenderArgs::parse(&args[1..]) {
        Ok(a) => render(&a),
        Err(e) => {
            echo_core::log_error!("出图参数错误：{e}");
            1
        }
    };
    Some(code)
}

/// 动画时钟的额外偏移：截图前把时间往后拨，保证所有动画都已结束。
static CLOCK_OFFSET_MS: AtomicU64 = AtomicU64::new(0);

struct RenderPlatform {
    window: Rc<MinimalSoftwareWindow>,
    start: Instant,
}

impl Platform for RenderPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.window.clone())
    }

    fn duration_since_start(&self) -> Duration {
        self.start.elapsed() + Duration::from_millis(CLOCK_OFFSET_MS.load(Ordering::Relaxed))
    }
}

fn render(a: &RenderArgs) -> i32 {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let platform = RenderPlatform {
        window: window.clone(),
        start: Instant::now(),
    };
    if let Err(e) = slint::platform::set_platform(Box::new(platform)) {
        echo_core::log_error!("出图：设置软件渲染平台失败：{e}");
        return 3;
    }
    let family = crate::fonts::register();

    let config = echo_core::paths::config_path()
        .ok()
        .map(|p| Config::load_or_default(&p))
        .unwrap_or_default();
    let start = config.day_start();
    let tz = config.record.time_zone();
    let today = daytime::logical_day(data::now_unix(), start, &tz);
    let loaded = data::open_db().and_then(|db| {
        data::load(&db, a.period, start, today, tz)
            .map_err(|e| echo_core::log_error!("出图：查询失败：{e}"))
            .ok()
    });
    let Some(loaded) = loaded.filter(|l| l.has_data) else {
        echo_core::log_warn!("出图：{} 没有数据", a.period.arg());
        return 2;
    };
    if a.long {
        return match loaded.long {
            Some(long) => render_long(
                &window,
                a,
                cards::long_to_slint(long, &loaded.icons),
                family,
            ),
            None => 2,
        };
    }
    let mut list = loaded.cards;
    if let Some(i) = a.card {
        if i >= list.len() {
            echo_core::log_error!("出图：卡片序号 {i} 超出范围");
            return 1;
        }
        list = vec![list.swap_remove(i)];
    }
    let n = list.len();

    let ui = match ReportRenderWindow::new() {
        Ok(ui) => ui,
        Err(e) => {
            echo_core::log_error!("出图：创建组件失败：{e}");
            return 3;
        }
    };
    let theme = ui.global::<Theme>();
    theme.set_font_family(family.into());
    theme.set_dark(a.dark);
    theme.set_accent_preset(a.accent.index() as i32);
    theme.set_system_reduce_motion(true);
    let models: Vec<_> = list.into_iter().map(cards::to_slint).collect();
    ui.set_cards(ModelRc::from(Rc::new(VecModel::from(models))));

    window.dispatch_event(WindowEvent::ScaleFactorChanged {
        scale_factor: SCALE,
    });
    let height = GAP + n as f32 * (CARD_H + GAP);
    window.set_size(LogicalSize::new(CARD_W + 2.0 * GAP, height));
    if let Err(e) = ui.show() {
        echo_core::log_error!("出图：显示组件失败：{e}");
        return 3;
    }
    snapshot_to_png(ui.window(), &a.out)
}

/// 长图：先按固定宽度量出内容高度，再把窗口设成这么高，一次截完整页。
fn render_long(
    window: &Rc<MinimalSoftwareWindow>,
    a: &RenderArgs,
    data: crate::ReportLongData,
    family: impl Into<slint::SharedString>,
) -> i32 {
    let ui = match ReportLongRenderWindow::new() {
        Ok(ui) => ui,
        Err(e) => {
            echo_core::log_error!("出图：创建长图组件失败：{e}");
            return 3;
        }
    };
    let theme = ui.global::<Theme>();
    theme.set_font_family(family.into());
    theme.set_dark(a.dark);
    theme.set_accent_preset(a.accent.index() as i32);
    theme.set_system_reduce_motion(true);
    ui.set_data(data);

    window.dispatch_event(WindowEvent::ScaleFactorChanged {
        scale_factor: LONG_SCALE,
    });
    window.set_size(LogicalSize::new(LONG_W, 1000.0));
    if let Err(e) = ui.show() {
        echo_core::log_error!("出图：显示长图组件失败：{e}");
        return 3;
    }
    // 宽度定下来之后量高度（自动换行的文字按这个宽度排）
    let height = ui.get_content_height().ceil().max(200.0);
    window.set_size(LogicalSize::new(LONG_W, height));
    snapshot_to_png(ui.window(), &a.out)
}

fn snapshot_to_png(window: &slint::Window, out: &std::path::Path) -> i32 {
    // 把时钟往后拨 10 秒，让入场动画 / 数字滚动全部走完
    CLOCK_OFFSET_MS.fetch_add(10_000, Ordering::Relaxed);
    slint::platform::update_timers_and_animations();

    let shot = match window.take_snapshot() {
        Ok(s) => s,
        Err(e) => {
            echo_core::log_error!("出图：截图失败：{e}");
            return 3;
        }
    };
    match super::png_out::write_rgb(out, shot.width(), shot.height(), shot.as_bytes()) {
        Ok(()) => {
            echo_core::log_info!(
                "出图：已写入 {}（{}×{}）",
                out.display(),
                shot.width(),
                shot.height()
            );
            0
        }
        Err(e) => {
            echo_core::log_error!("出图：写 PNG 失败：{e}");
            3
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::date;

    fn os(v: &[&str]) -> Vec<OsString> {
        v.iter().map(OsString::from).collect()
    }

    #[test]
    fn args_roundtrip() {
        let a = RenderArgs {
            period: ReportPeriod::Week(date!(2026 - 11 - 30)),
            out: PathBuf::from(r"C:\Users\me\Pictures\Echo 周报.png"),
            dark: true,
            accent: AccentPreset::Mint,
            card: Some(3),
            long: false,
        };
        let v = a.to_args();
        assert_eq!(v[0], FLAG);
        assert_eq!(RenderArgs::parse(&v[1..]), Ok(a.clone()));
        let long = RenderArgs {
            card: None,
            long: true,
            ..a
        };
        let v = long.to_args();
        assert_eq!(v.last().unwrap(), "--long");
        assert_eq!(RenderArgs::parse(&v[1..]), Ok(long));
    }

    #[test]
    fn rejects_bad_args() {
        assert!(RenderArgs::parse(&os(&["week", "2026-11-30"])).is_err());
        assert!(RenderArgs::parse(&os(&["day", "2026", "a.png"])).is_err());
        assert!(RenderArgs::parse(&os(&["year", "2026", "a.png", "--accent", "neon"])).is_err());
        assert!(RenderArgs::parse(&os(&["year", "2026", "a.png", "--what"])).is_err());
        let ok = RenderArgs::parse(&os(&["month", "2026-11", "a.png"])).unwrap();
        assert_eq!(ok.accent, AccentPreset::Apricot);
        assert!(!ok.dark);
        assert_eq!(ok.card, None);
        assert!(!ok.long);
    }
}
