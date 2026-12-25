//! 主页（DESIGN.md 11.1）：问候、今日屏幕时间 + 时间色带、三张统计卡、最常用应用、本周。
//!
//! 数据流：进入主页时、以及窗口可见且主页在前台时每 5 秒，向后台线程（[`data::Worker`]）发一次刷新；
//! 它用只读数据库查今日汇总，再通过管道向 daemon 要未落盘的增量并合并，整理成 [`view::HomeView`]，
//! 用 `slint::invoke_from_event_loop` 交回界面线程写入 `HomeData`。daemon 没运行时静默忽略。

mod data;
pub(crate) mod png;
mod view;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::mpsc;
use std::time::Duration;

use echo_core::convert::lines::TimeOfDay;
use slint::{ComponentHandle, Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel};
use windows_sys::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindowVisible};

use super::sync_model;
use crate::app::AppCtx;
use crate::{AppWindow, BoboPose, HomeAppRow, HomeData, HomeWeekDay, Page, Router};

const REFRESH_INTERVAL: Duration = Duration::from_secs(5);
/// 点「启动」后等 daemon 建好管道再刷新
const DAEMON_START_WAIT: Duration = Duration::from_millis(1500);

struct HomeState {
    ui: slint::Weak<AppWindow>,
    ctx: Rc<AppCtx>,
    tx: RefCell<Option<mpsc::Sender<data::Job>>>,
    generation: Cell<u64>,
    /// 有一次刷新还没回来时不再发新的
    busy: Cell<bool>,
    /// 打开界面时发现后台没在运行，已经自动拉起过一次（只试一次，失败时仍显示「开始记录」按钮）
    auto_started: Cell<bool>,
    icons: RefCell<HashMap<i64, Image>>,
    timeline: RefCell<Vec<view::Segment>>,
    ticks: Rc<VecModel<slint::SharedString>>,
    apps: Rc<VecModel<HomeAppRow>>,
    week: Rc<VecModel<HomeWeekDay>>,
    timer: slint::Timer,
}

thread_local! {
    /// 后台线程的结果通过 `invoke_from_event_loop` 回到界面线程后，在这里找到页面状态。
    static STATE: RefCell<Option<Rc<HomeState>>> = const { RefCell::new(None) };
}

pub fn setup(ui: &AppWindow, ctx: &Rc<AppCtx>) {
    let state = Rc::new(HomeState {
        ui: ui.as_weak(),
        ctx: ctx.clone(),
        tx: RefCell::new(None),
        generation: Cell::new(0),
        busy: Cell::new(false),
        auto_started: Cell::new(false),
        icons: RefCell::new(HashMap::new()),
        timeline: RefCell::default(),
        ticks: Rc::new(VecModel::default()),
        apps: Rc::new(VecModel::default()),
        week: Rc::new(VecModel::default()),
        timer: slint::Timer::default(),
    });
    STATE.with(|s| *s.borrow_mut() = Some(state.clone()));

    let data = ui.global::<HomeData>();
    data.set_timeline_ticks(ModelRc::from(state.ticks.clone()));
    data.set_top_apps(ModelRc::from(state.apps.clone()));
    data.set_week(ModelRc::from(state.week.clone()));
    sync_model(
        &state.ticks,
        view::ticks(ctx.config().day_start())
            .into_iter()
            .map(Into::into)
            .collect(),
    );
    // 问候语只依赖钟点，先填上，查询回来之前标题就不是空的
    let tod = TimeOfDay::at(now_unix(), &ctx.config().record.time_zone());
    data.set_greeting(tod.greeting().into());
    data.set_bobo_pose(pose(tod));
    // 节日彩蛋：节日插画 + 节日文案替换今日一句
    if let Some((festive, line)) = crate::pages::achievement::festival::today(ctx) {
        data.set_bobo_pose(festive);
        data.set_bobo_line(line.into());
    }

    {
        let weak = Rc::downgrade(&state);
        data.on_start_daemon(move || {
            if let Some(state) = weak.upgrade() {
                state.start_daemon();
            }
        });
    }

    {
        let weak = Rc::downgrade(&state);
        ctx.on_page_shown(move |page| {
            if page == Page::Home
                && let Some(state) = weak.upgrade()
            {
                state.refresh(true);
            }
        });
    }

    let weak = Rc::downgrade(&state);
    state
        .timer
        .start(slint::TimerMode::Repeated, REFRESH_INTERVAL, move || {
            if let Some(state) = weak.upgrade()
                && state.should_auto_refresh()
            {
                state.refresh(false);
            }
        });
}

use crate::clock::now_unix;

/// 设了 `ECHO_NO_DAEMON`（演示数据、截图脚本）时不自动启动后台记录程序。
fn auto_start_allowed() -> bool {
    std::env::var_os("ECHO_NO_DAEMON").is_none_or(|v| v.is_empty())
        && std::env::current_exe().is_ok_and(|exe| exe.with_file_name("EchoDaemon.exe").exists())
}

/// 时段 → 波波的插画（与 `echo_core::convert` 的设定一致）。
fn pose(tod: TimeOfDay) -> BoboPose {
    match tod.bobo_illustration() {
        "bobo-tea" => BoboPose::Tea,
        "bobo-wave" => BoboPose::Wave,
        "bobo-idle" => BoboPose::Idle,
        "bobo-blanket" => BoboPose::Blanket,
        "bobo-nap" => BoboPose::Nap,
        _ => BoboPose::Wave,
    }
}

/// 主窗口可见且没有最小化。
pub(super) fn window_visible() -> bool {
    match crate::window::hwnd() {
        // SAFETY: 只读窗口状态，句柄失效时返回 0
        Some(hwnd) => unsafe { IsWindowVisible(hwnd) != 0 && IsIconic(hwnd) == 0 },
        None => false,
    }
}

impl HomeState {
    fn should_auto_refresh(&self) -> bool {
        let Some(ui) = self.ui.upgrade() else {
            return false;
        };
        ui.global::<Router>().get_current() == Page::Home && window_visible()
    }

    fn refresh(&self, refresh_report: bool) {
        if self.busy.get() && !refresh_report {
            return;
        }
        let job = data::Job {
            refresh_report,
            day_start: self.ctx.config().day_start(),
            tz: self.ctx.config().record.time_zone(),
            pipe_name: self.ctx.pipe.name().to_string(),
        };
        let mut tx = self.tx.borrow_mut();
        let sender = tx.get_or_insert_with(|| spawn_worker(self.generation.get()));
        if sender.send(job).is_err() {
            // 后台线程意外退出：下次重新起一个
            *tx = None;
            return;
        }
        self.busy.set(true);
    }

    fn start_daemon(self: &Rc<Self>) {
        let Some(ui) = self.ui.upgrade() else { return };
        let path = std::env::current_exe().map(|exe| exe.with_file_name("EchoDaemon.exe"));
        match path.and_then(|p| std::process::Command::new(p).spawn()) {
            Ok(_) => {
                echo_core::log_info!("主页：已启动 EchoDaemon.exe");
                ui.global::<HomeData>().set_daemon_starting(true);
                let weak = Rc::downgrade(self);
                slint::Timer::single_shot(DAEMON_START_WAIT, move || {
                    if let Some(state) = weak.upgrade() {
                        state.refresh(false);
                    }
                });
            }
            Err(e) => echo_core::log_error!("主页：启动 EchoDaemon.exe 失败：{e}"),
        }
    }

    fn apply(&self, out: data::Output) {
        self.busy.set(false);
        let Some(ui) = self.ui.upgrade() else { return };
        {
            let mut icons = self.icons.borrow_mut();
            for (id, px) in out.icons {
                if let Some((w, h, rgba)) = px {
                    let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&rgba, w, h);
                    icons.insert(id, Image::from_rgba8(buf));
                }
            }
        }
        let v = out.view;
        let d = ui.global::<HomeData>();
        d.set_greeting(v.greeting.into());
        d.set_together(v.together.into());
        match crate::pages::achievement::festival::today(&self.ctx) {
            Some((festive, line)) => {
                d.set_bobo_pose(festive);
                d.set_bobo_line(line.into());
            }
            None => {
                d.set_bobo_pose(pose(v.time_of_day));
                d.set_bobo_line(v.bobo_line.into());
            }
        }
        #[cfg(debug_assertions)]
        let daemon_running = v.daemon_running || crate::snapshot::pretend_daemon();
        #[cfg(not(debug_assertions))]
        let daemon_running = v.daemon_running;
        d.set_daemon_running(daemon_running);
        if daemon_running {
            d.set_daemon_starting(false);
        } else if !self.auto_started.replace(true) && auto_start_allowed() {
            // 记录程序应该一直在后台运行：打开界面时没在运行就自动启动它
            if let Some(state) = STATE.with(|s| s.borrow().clone()) {
                state.start_daemon();
            }
        }
        d.set_has_data(v.has_data);
        d.set_screen_hours(v.screen_hours);
        d.set_screen_minutes(v.screen_minutes);
        d.set_screen_compare(v.compare.into());
        d.set_keys(v.keys as f32);
        d.set_clicks(v.clicks as f32);
        d.set_mileage(v.mileage);
        d.set_mileage_decimals(v.mileage_decimals);
        d.set_mileage_unit(v.mileage_unit.into());
        d.set_key_hint(v.key_hint.into());
        d.set_click_hint(v.click_hint.into());
        d.set_mileage_hint(v.mileage_hint.into());
        d.set_week_caption(v.week_caption.into());
        d.set_show_report(out.report.is_some());
        if let Some(text) = out.report {
            d.set_report_title("上周周报已生成".into());
            d.set_report_text(text.into());
        }

        if *self.timeline.borrow() != v.timeline {
            d.set_timeline(super::timeline::model(&v.timeline));
            self.timeline.replace(v.timeline);
        }
        sync_model(&self.ticks, v.ticks.into_iter().map(Into::into).collect());
        let icons = self.icons.borrow();
        sync_model(
            &self.apps,
            v.apps
                .into_iter()
                .map(|a| {
                    let icon = icons.get(&a.app_id).cloned();
                    HomeAppRow {
                        app_id: a.app_id as i32,
                        initial: a
                            .name
                            .chars()
                            .next()
                            .map(String::from)
                            .unwrap_or_default()
                            .into(),
                        name: a.name.into(),
                        has_icon: icon.is_some(),
                        icon: icon.unwrap_or_default(),
                        duration: a.duration.into(),
                        percent: a.percent.into(),
                        share: a.share,
                    }
                })
                .collect(),
        );
        sync_model(
            &self.week,
            v.week
                .into_iter()
                .map(|w| HomeWeekDay {
                    label: w.label.into(),
                    value: w.value,
                    tip: w.tip.into(),
                    today: w.today,
                    future: w.future,
                })
                .collect(),
        );
        d.set_loading(false);
    }
}

/// 维护提交后断开缓存旧应用 ID 的查询线程，忽略已经投递到 UI 的旧结果。
pub(super) fn data_changed() {
    STATE.with(|slot| {
        let Some(state) = slot.borrow().clone() else {
            return;
        };
        state.generation.set(state.generation.get().wrapping_add(1));
        state.tx.borrow_mut().take();
        state.busy.set(false);
        state.icons.borrow_mut().clear();
    });
}

/// 起后台线程：串行处理刷新请求（积压时只做最新的一次），结果交回界面线程。
fn spawn_worker(generation: u64) -> mpsc::Sender<data::Job> {
    let (tx, rx) = mpsc::channel::<data::Job>();
    let spawned = std::thread::Builder::new()
        .name("home-data".into())
        .spawn(move || {
            let mut worker = data::Worker::default();
            while let Ok(mut job) = rx.recv() {
                while let Ok(newer) = rx.try_recv() {
                    job = newer;
                }
                let out = worker.run(&job);
                let sent = slint::invoke_from_event_loop(move || {
                    STATE.with(|s| {
                        if let Some(state) = s.borrow().as_ref()
                            && state.generation.get() == generation
                        {
                            state.apply(out);
                        }
                    });
                });
                if sent.is_err() {
                    break; // 事件循环已经结束
                }
            }
        });
    if let Err(e) = spawned {
        echo_core::log_error!("主页：启动后台查询线程失败：{e}");
    }
    tx
}
