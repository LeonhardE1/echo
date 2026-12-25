//! 开发用的离屏截图（只在 debug 构建里）：
//!
//! ```text
//! Echo.exe --snapshot <输出目录> [--dark] [--accent <预设>] [--size <宽>x<高>] [--scale <倍数>] [--pages home,screen,...] [--celebrate] [--daemon-ok]
//! ```
//!
//! 用软件渲染器离屏创建完整的 `AppWindow`，照常 `setup_all` 加载真实数据，依次切到每个页面，
//! 等后台查询和动画走完后各存一张 `<页面>.png`。不开窗口、不抢前台焦点，改界面时用来对照效果。
//! `--daemon-ok` 让主页把后台当作在运行（截图时没有 daemon，否则会显示「后台记录没有在运行」）。
//! 用 `ECHO_DATA_DIR` 指向一份数据副本，避免改动正式数据（例如庆祝卡片看完会清空待庆祝列表）。

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use echo_core::config::AccentPreset;
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{EventLoopProxy, Platform, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, EventLoopError, LogicalSize};

use crate::{AchievementData, AppWindow, DeveloperData, Page, Router, SettingsData, Theme};

pub const FLAG: &str = "--snapshot";

type Job = Box<dyn FnOnce() + Send>;

static CLOCK_OFFSET_MS: AtomicU64 = AtomicU64::new(0);
static PRETEND_DAEMON: AtomicBool = AtomicBool::new(false);

/// 截图时是否把后台当作在运行（`--daemon-ok`）。
pub fn pretend_daemon() -> bool {
    PRETEND_DAEMON.load(Ordering::Relaxed)
}

struct Proxy(Arc<Mutex<VecDeque<Job>>>);

impl EventLoopProxy for Proxy {
    fn quit_event_loop(&self) -> Result<(), EventLoopError> {
        Ok(())
    }
    fn invoke_from_event_loop(&self, event: Job) -> Result<(), EventLoopError> {
        self.0
            .lock()
            .map_err(|_| EventLoopError::EventLoopTerminated)?
            .push_back(event);
        Ok(())
    }
}

struct SnapPlatform {
    window: Rc<MinimalSoftwareWindow>,
    start: Instant,
    queue: Arc<Mutex<VecDeque<Job>>>,
}

#[cfg(test)]
thread_local! {
    static CLIPBOARD: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

impl Platform for SnapPlatform {
    #[cfg(test)]
    fn set_clipboard_text(&self, text: &str, _: slint::platform::Clipboard) {
        CLIPBOARD.with_borrow_mut(|value| text.clone_into(value));
    }

    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.window.clone())
    }
    fn duration_since_start(&self) -> Duration {
        self.start.elapsed() + Duration::from_millis(CLOCK_OFFSET_MS.load(Ordering::Relaxed))
    }
    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        Some(Box::new(Proxy(self.queue.clone())))
    }
}

struct Args {
    out: PathBuf,
    dark: bool,
    accent: Option<AccentPreset>,
    width: f32,
    height: f32,
    scale: f32,
    pages: Vec<String>,
    celebrate: bool,
}

fn parse(args: &[OsString]) -> Result<Args, String> {
    let s = |i: usize| args.get(i).and_then(|a| a.to_str()).unwrap_or_default();
    let mut a = Args {
        out: PathBuf::from(args.first().ok_or("缺少输出目录")?),
        dark: false,
        accent: None,
        width: 1200.0,
        height: 780.0,
        scale: 1.0,
        pages: [
            "home",
            "screen",
            "keyboard",
            "notifications",
            "settings",
            "achievements",
            "report",
        ]
        .iter()
        .map(|p| (*p).to_owned())
        .collect(),
        celebrate: false,
    };
    let mut i = 1;
    while i < args.len() {
        match s(i) {
            "--dark" => a.dark = true,
            "--celebrate" => a.celebrate = true,
            "--daemon-ok" => PRETEND_DAEMON.store(true, Ordering::Relaxed),
            "--accent" => {
                i += 1;
                a.accent = Some(AccentPreset::parse(s(i)).ok_or("无法识别的强调色")?);
            }
            "--size" => {
                i += 1;
                let (w, h) = s(i).split_once('x').ok_or("尺寸格式是 宽x高")?;
                a.width = w.parse().map_err(|_| "宽度不是数字")?;
                a.height = h.parse().map_err(|_| "高度不是数字")?;
            }
            "--scale" => {
                i += 1;
                a.scale = s(i).parse().map_err(|_| "倍数不是数字")?;
                if !(1.0..=4.0).contains(&a.scale) {
                    return Err("倍数应在 1 到 4 之间".into());
                }
            }
            "--pages" => {
                i += 1;
                a.pages = s(i).split(',').map(str::to_owned).collect();
            }
            other => return Err(format!("未知参数：{other}")),
        }
        i += 1;
    }
    Ok(a)
}

fn page_of(name: &str) -> Option<Page> {
    Some(match name {
        "home" => Page::Home,
        "screen" => Page::Screen,
        "keyboard" => Page::Keyboard,
        "notifications" => Page::Notifications,
        "settings" | "settings-record" | "settings-privacy" | "settings-about" | "developer" => {
            Page::Settings
        }
        "achievements" => Page::Achievements,
        "report" => Page::Report,
        _ => return None,
    })
}

/// 命令行是 `--snapshot ...` 时截图并返回退出码；否则返回 `None`。
pub fn run_if_requested() -> Option<i32> {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if args.first().is_none_or(|a| a != FLAG) {
        return None;
    }
    Some(match parse(&args[1..]) {
        Ok(a) => match run(&a) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("snapshot: {e}");
                3
            }
        },
        Err(e) => {
            eprintln!("snapshot: {e}");
            1
        }
    })
}

fn run(a: &Args) -> Result<(), String> {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let queue = Arc::new(Mutex::new(VecDeque::new()));
    slint::platform::set_platform(Box::new(SnapPlatform {
        window: window.clone(),
        start: Instant::now(),
        queue: queue.clone(),
    }))
    .map_err(|e| e.to_string())?;

    let family = crate::fonts::register();
    let ctx = crate::app::AppCtx::load();
    let ui = AppWindow::new().map_err(|e| e.to_string())?;
    ui.global::<Theme>().set_font_family(family.into());
    crate::theme::apply(&ui, &ctx.config().appearance);
    let theme = ui.global::<Theme>();
    theme.set_dark(a.dark);
    if let Some(acc) = a.accent {
        theme.set_accent_preset(acc.index() as i32);
    }
    {
        let c = ctx.clone();
        ui.global::<Router>()
            .on_navigated(move |page| c.page_shown(page));
    }
    crate::pages::setup_all(&ui, &ctx);
    if !a.celebrate {
        ui.global::<AchievementData>().set_celebrate_visible(false);
    }

    window.dispatch_event(WindowEvent::ScaleFactorChanged {
        scale_factor: a.scale,
    });
    window.set_size(LogicalSize::new(a.width, a.height));
    ui.show().map_err(|e| e.to_string())?;
    ctx.page_shown(Page::Home);

    let pump = |ms: u64| {
        let end = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < end {
            let jobs: Vec<Job> = queue
                .lock()
                .map(|mut q| q.drain(..).collect())
                .unwrap_or_default();
            for j in jobs {
                j();
            }
            CLOCK_OFFSET_MS.fetch_add(200, Ordering::Relaxed);
            slint::platform::update_timers_and_animations();
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    pump(600);

    std::fs::create_dir_all(&a.out).map_err(|e| e.to_string())?;
    for name in &a.pages {
        let Some(page) = page_of(name) else {
            return Err(format!("未知页面：{name}"));
        };
        if page == Page::Settings {
            ui.global::<SettingsData>()
                .set_section(match name.as_str() {
                    "settings-record" => 1,
                    "settings-privacy" => 2,
                    "settings-about" => 3,
                    "developer" => {
                        let dev = ui.global::<DeveloperData>();
                        dev.set_enabled(true);
                        4
                    }
                    _ => 0,
                });
        }
        if page == Page::Report {
            crate::pages::report::open(&ui, 0, Page::Screen);
        } else {
            ui.global::<Router>().invoke_go(page);
        }
        pump(900);
        let shot = ui.window().take_snapshot().map_err(|e| e.to_string())?;
        let path = a.out.join(format!("{name}.png"));
        crate::pages::report::png_out::write_rgb(
            &path,
            shot.width(),
            shot.height(),
            shot.as_bytes(),
        )
        .map_err(|e| e.to_string())?;
        println!("{}", path.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Layout;
    use slint::{LogicalPosition, platform::PointerEventButton};

    #[test]
    fn sidebar_and_settings_interactions() {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(SnapPlatform {
            window: window.clone(),
            start: Instant::now(),
            queue: Arc::default(),
        }))
        .unwrap();
        let ui = AppWindow::new().unwrap();
        ui.global::<Theme>().set_system_reduce_motion(true);
        window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1. });
        window.set_size(LogicalSize::new(1200., 780.));
        ui.show().unwrap();
        let layout = ui.global::<Layout>();
        let click = |x: f32, y: f32| {
            let position = LogicalPosition::new(x, y);
            let button = PointerEventButton::Left;
            window.dispatch_event(WindowEvent::PointerMoved { position });
            window.dispatch_event(WindowEvent::PointerPressed { position, button });
            window.dispatch_event(WindowEvent::PointerReleased { position, button });
            CLOCK_OFFSET_MS.fetch_add(600, Ordering::Relaxed);
            slint::platform::update_timers_and_animations();
        };
        slint::platform::update_timers_and_animations();
        ui.window().take_snapshot().unwrap();
        assert_eq!(layout.get_content_width(), 1071.);
        click(32., 120.);
        assert_eq!(ui.global::<Router>().get_current(), Page::Screen);
        let refreshed = Rc::new(std::cell::RefCell::new(Vec::new()));
        let sections = refreshed.clone();
        ui.global::<SettingsData>()
            .on_refresh_section(move |i| sections.borrow_mut().push(i));
        click(32., 752.);
        assert_eq!(ui.global::<Router>().get_current(), Page::Settings);
        click(150., 220.);
        let data = ui.global::<SettingsData>();
        assert_eq!(data.get_section(), 2);
        assert!(data.get_can_start());
        data.set_picking(true);
        assert!(!data.get_can_start());
        data.set_picking(false);
        data.set_confirm_import(true);
        assert!(!data.get_can_start());
        let _ = ui.window().take_snapshot().unwrap();
        data.set_importing(true);
        data.set_confirm_import(false);
        assert!(!data.get_can_start());
        data.set_importing(false);
        data.set_exporting(true);
        assert!(!data.get_can_start());
        data.set_exporting(false);
        data.set_confirm_delete(true);
        assert!(!data.get_can_start());
        data.set_confirm_delete(false);
        data.set_deleting(true);
        assert!(!data.get_can_start());
        data.set_deleting(false);
        assert!(data.get_can_start());
        click(32., 120.);
        click(32., 752.);
        assert_eq!(*refreshed.borrow(), [0, 2, 2]);
        click(150., 128.);
        assert_eq!(ui.global::<SettingsData>().get_section(), 0);
        let chosen = Rc::new(std::cell::Cell::new(-1));
        let selected = chosen.clone();
        ui.global::<SettingsData>()
            .on_set_theme(move |i| selected.set(i));
        click(740., 200.);
        assert_eq!(chosen.get(), 1);
        click(150., 312.);
        assert_eq!(ui.global::<SettingsData>().get_section(), 4);
        let dev = ui.global::<DeveloperData>();
        assert!(!dev.get_enabled());
        click(1148., 140.);
        assert!(dev.get_enabled());
        click(1110., 254.);
        CLIPBOARD.with_borrow(|text| assert!(text.contains("1200 × 780"), "{text:?}"));
        ui.global::<Theme>().set_system_reduce_motion(false);
        click(1148., 444.);
        assert!(dev.get_show_size());
        click(1148., 508.);
        assert!(ui.global::<Theme>().get_reduce_motion());
        // 模拟今天：前一天 / 后一天 / 回到今天都把新的偏移交给 Rust
        let offsets = Rc::new(std::cell::RefCell::new(Vec::new()));
        let got = offsets.clone();
        dev.on_set_date_offset(move |d| got.borrow_mut().push(d));
        click(1046., 572.);
        click(860., 572.);
        assert_eq!(*offsets.borrow(), [1, -1]);
        dev.set_date_offset(3);
        click(1124., 572.);
        assert_eq!(offsets.borrow().last(), Some(&0));
        dev.set_date_offset(0);
        click(1110., 636.);
        assert!(dev.get_preview());
        assert!(!ui.global::<AchievementData>().get_celebrate_visible());
        window.dispatch_event(WindowEvent::KeyPressed {
            text: slint::platform::Key::Escape.into(),
        });
        assert!(!dev.get_preview());
        click(1148., 140.);
        assert!(!dev.get_enabled());
        assert!(!dev.get_show_size());
        assert!(!ui.global::<Theme>().get_preview_reduce_motion());
        window.set_size(LogicalSize::new(960., 640.));
        slint::platform::update_timers_and_animations();
        assert!(layout.get_compact());
        assert_eq!(layout.get_content_width(), 831.);

        // 紧凑布局下通知页足够长。验证滚轮确实移动了内容，切页后仍能恢复原滚动位置。
        let advance = |ms| {
            CLOCK_OFFSET_MS.fetch_add(ms, Ordering::Relaxed);
            slint::platform::update_timers_and_animations();
            let shot = ui.window().take_snapshot().unwrap();
            // 只比较标题所在区域，避开侧栏、滚动条和预览插画。
            shot.as_slice()
                .chunks_exact(shot.width() as usize)
                .skip(50)
                .take(180)
                .flat_map(|row| row[90..400].iter().copied())
                .collect::<Vec<_>>()
        };
        let router = ui.global::<Router>();
        router.invoke_go(Page::Notifications);
        let top = advance(600);
        window.dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(480., 310.),
            delta_x: 0.,
            delta_y: -120.,
        });
        let scrolled = advance(600);
        assert!(top != scrolled, "滚动后标题区域应发生变化");
        router.invoke_go(Page::Screen);
        advance(600);
        router.invoke_go(Page::Notifications);
        assert!(advance(60) != scrolled, "再次进入页面时仍应有淡入过渡");
        assert!(advance(600) == scrolled, "返回通知页后滚动位置应保持不变");

        verify_timeline_and_long_table(&ui, &window);
    }

    // Slint 的事件代理只能注册一次，复用上面的离屏窗口和紧凑布局。
    fn verify_timeline_and_long_table(ui: &AppWindow, window: &MinimalSoftwareWindow) {
        use crate::{HomeData, ScreenAppRow, ScreenData, TimelineSegment, TooltipState};
        use slint::{Model, ModelRc, VecModel};

        let advance = |ms| {
            CLOCK_OFFSET_MS.fetch_add(ms, Ordering::Relaxed);
            slint::platform::update_timers_and_animations();
        };
        let router = ui.global::<Router>();
        ui.global::<Theme>().set_system_reduce_motion(true);
        crate::pages::timeline::setup(ui);
        let home = ui.global::<HomeData>();
        home.set_has_data(true);
        home.set_loading(false);
        home.set_timeline(VecModel::from_slice(&[
            TimelineSegment {
                start: 0.0,
                end: 0.4,
                app_id: 1,
                tip: "A".into(),
            },
            TimelineSegment {
                start: 0.4,
                end: 0.8,
                app_id: 2,
                tip: "B".into(),
            },
        ]));
        router.invoke_go(Page::Home);
        advance(1);
        advance(600);
        let color = ui.global::<Theme>().get_data().row_data(1).unwrap();
        let find_color = |x: usize| {
            let shot = ui.window().take_snapshot().unwrap();
            shot.as_slice()
                .chunks_exact(shot.width() as usize)
                .enumerate()
                .find_map(|(y, row)| {
                    let p = row[x];
                    (p.r == color.red() && p.g == color.green() && p.b == color.blue())
                        .then_some(y as f32)
                })
        };
        let y = find_color(250).expect("时间色带应按应用颜色绘制") + 5.;
        let tip = ui.global::<TooltipState>();
        // 等待悬停延迟和淡入结束，检查提示框实际绘制的位置。
        let check_tooltip = |x, y, sample_x: usize| {
            window.dispatch_event(WindowEvent::PointerMoved {
                position: LogicalPosition::new(x, y),
            });
            advance(1);
            advance(400);
            ui.window().take_snapshot().unwrap();
            advance(200);
            let shot = ui.window().take_snapshot().unwrap();
            assert!(tip.get_shown());
            assert!(tip.get_anchor_width() > 0. && tip.get_anchor_height() > 0.);
            let background = ui.global::<Theme>().get_text();
            let pixel = shot.as_slice()[y as usize * shot.width() as usize + sample_x];
            assert_eq!(
                (pixel.r, pixel.g, pixel.b),
                (background.red(), background.green(), background.blue()),
                "悬停 ({x}, {y}) 时，({sample_x}, {y}) 应在提示框内"
            );
        };
        // 取按钮右侧提示框的内边距，避开文字。
        check_tooltip(32., 120., 66);
        for (x, text) in [(250., "A"), (600., "B"), (880., "")] {
            window.dispatch_event(WindowEvent::PointerMoved {
                position: LogicalPosition::new(x, y),
            });
            advance(1);
            advance(400);
            assert_eq!(tip.get_shown(), !text.is_empty());
            if !text.is_empty() {
                assert_eq!(tip.get_text(), text);
            }
        }

        let screen = ui.global::<ScreenData>();
        screen.set_has_data(true);
        screen.set_loading(false);
        let bar = crate::ScreenBar {
            tip: "12月19日 周六 · 25 分钟\nMicrosoft Edge Beta  13 分钟\nEcho  12 分钟".into(),
            ..Default::default()
        };
        screen.set_bars(ModelRc::new(VecModel::from(vec![bar; 7])));
        screen.set_apps(ModelRc::new(VecModel::from(
            (0..300)
                .map(|i| ScreenAppRow {
                    app_id: 8 * i + 1,
                    name: format!("Test {i}").into(),
                    ..Default::default()
                })
                .collect::<Vec<_>>(),
        )));
        let opened = Rc::new(std::cell::Cell::new(0));
        let selected = opened.clone();
        screen.on_open_app(move |id| selected.set(id));
        router.invoke_go(Page::Screen);
        advance(1);
        advance(600);
        ui.window().take_snapshot().unwrap();
        ui.global::<Theme>().set_dark(true);
        // 周六的长提示在右侧放不下，应贴着该列左边显示。
        check_tooltip(747., 394., 684);
        ui.global::<Theme>().set_dark(false);
        window.dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(480., 310.),
            delta_x: 0.,
            delta_y: -10000.,
        });
        advance(600);
        let y = find_color(120).expect("快速滚动后应用行仍应显示") + 5.;
        let position = LogicalPosition::new(120., y);
        let button = PointerEventButton::Left;
        window.dispatch_event(WindowEvent::PointerPressed { position, button });
        window.dispatch_event(WindowEvent::PointerReleased { position, button });
        assert!(
            opened.get() > 8 * 150,
            "应打开滚动后可见的应用，实际为 {}",
            opened.get()
        );
    }
}
