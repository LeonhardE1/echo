//! 屏幕使用页（DESIGN.md 11.2）：日 / 周 / 月切换 + 日期导航、汇总、主图（时间轴 / 堆叠柱 / 日历热力图）、
//! 应用表格、单个应用详情（同页二级视图）、报告入口。
//!
//! 数据流：进入页面、切换期间、打开详情时向后台线程（[`data::Worker`]）发一次查询；它一次读出期间内的
//! 前台区间（当前期间再合并 daemon 未落盘的部分），在内存里算好全部图表，交回界面线程写入 `ScreenData`。
//! 每次请求带序号，过期的结果直接丢弃。

mod charts;
mod data;
mod detail;
mod period;
mod view;

/// 应用图标 PNG 解码器与主页共用同一份实现。
#[path = "home/png.rs"]
#[allow(
    clippy::duplicate_mod,
    reason = "主页的 png 模块是私有的，这里按路径复用同一份解码器"
)]
mod png;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::mpsc;

use echo_core::daytime;
use echo_core::model::AppId;
use slint::{ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel};
use time::Date;

use self::period::{Mode, Period};
use crate::app::AppCtx;
use crate::{AppWindow, Page, Router, ScreenAppRow, ScreenData, ScreenDetail};

mod convert;

/// 应用表格默认显示的行数，其余点「展开」再显示。
const APPS_COLLAPSED: usize = 8;

struct ScreenState {
    ui: slint::Weak<AppWindow>,
    ctx: Rc<AppCtx>,
    tx: RefCell<Option<mpsc::Sender<data::Job>>>,
    generation: Cell<u64>,
    seq: Cell<u64>,
    period: Cell<Period>,
    last_day: Cell<Date>,
    timer: slint::Timer,
    busy: Cell<bool>,
    detail: Cell<Option<AppId>>,
    show_all: Cell<bool>,
    /// 保留上次查询结果，用于增量更新图表、展开应用表和查日历对应的日期。
    view: RefCell<view::ScreenView>,
    apps: Rc<VecModel<ScreenAppRow>>,
    icons: RefCell<HashMap<AppId, Image>>,
}

thread_local! {
    /// 后台线程的结果通过 `invoke_from_event_loop` 回到界面线程后，在这里找到页面状态。
    static STATE: RefCell<Option<Rc<ScreenState>>> = const { RefCell::new(None) };
}

pub fn setup(ui: &AppWindow, ctx: &Rc<AppCtx>) {
    let state = Rc::new(ScreenState {
        ui: ui.as_weak(),
        ctx: ctx.clone(),
        tx: RefCell::new(None),
        generation: Cell::new(0),
        seq: Cell::new(0),
        period: Cell::new(Period::containing(Mode::Week, today(ctx))),
        last_day: Cell::new(today(ctx)),
        timer: slint::Timer::default(),
        busy: Cell::new(false),
        detail: Cell::new(None),
        show_all: Cell::new(false),
        view: RefCell::default(),
        apps: Rc::default(),
        icons: RefCell::new(HashMap::new()),
    });
    STATE.with(|s| *s.borrow_mut() = Some(state.clone()));
    state.sync_header();

    let d = ui.global::<ScreenData>();
    d.set_apps(ModelRc::from(state.apps.clone()));
    let w = Rc::downgrade(&state);
    let with = move |f: &dyn Fn(&Rc<ScreenState>)| {
        if let Some(s) = w.upgrade() {
            f(&s);
        }
    };
    let with = Rc::new(with);
    macro_rules! on {
        ($setter:ident, |$s:ident $(, $arg:ident)*| $body:expr) => {{
            let with = with.clone();
            d.$setter(move |$($arg),*| with(&|$s: &Rc<ScreenState>| $body));
        }};
    }
    on!(on_select_mode, |s, i| s.navigate(Period::containing(
        Mode::from_index(i),
        s.anchor_for_mode()
    )));
    on!(on_prev, |s| s.navigate(s.period.get().prev()));
    on!(on_next, |s| {
        let next = s.period.get().next();
        if next.first <= today(&s.ctx) {
            s.navigate(next);
        }
    });
    on!(on_go_today, |s| s.navigate(Period::containing(
        s.period.get().mode,
        today(&s.ctx)
    )));
    on!(on_open_day, |s, i| {
        let day = s.view.borrow().heat_days.get(i as usize).copied().flatten();
        if let Some(day) = day.filter(|d| *d <= today(&s.ctx)) {
            s.navigate(Period::containing(Mode::Day, day));
        }
    });
    on!(on_open_app, |s, id| s.open_app(AppId::from(id)));
    on!(on_close_app, |s| s.close_app());
    on!(on_toggle_all, |s| {
        s.show_all.set(!s.show_all.get());
        s.sync_rows();
    });
    on!(on_open_report, |s, kind| {
        if let Some(ui) = s.ui.upgrade() {
            super::report::open(&ui, kind, Page::Screen);
        }
    });

    let w = Rc::downgrade(&state);
    ctx.on_page_shown(move |page| {
        if page == Page::Screen
            && let Some(s) = w.upgrade()
        {
            s.follow_today();
            s.refresh();
        }
    });

    let w = Rc::downgrade(&state);
    state.timer.start(
        slint::TimerMode::Repeated,
        std::time::Duration::from_secs(5),
        move || {
            if let Some(s) = w.upgrade()
                && !s.busy.get()
                && let Some(ui) = s.ui.upgrade()
                && ui.global::<Router>().get_current() == Page::Screen
                && super::home::window_visible()
                && s.period.get().contains(s.last_day.get())
            {
                s.follow_today();
                s.refresh();
            }
        },
    );
}

fn today(ctx: &AppCtx) -> Date {
    daytime::logical_day(
        data::now_unix(),
        ctx.config().day_start(),
        &ctx.config().record.time_zone(),
    )
}

impl ScreenState {
    /// 查看当前期间时自动跨日、周、月，翻看历史时保留选择。
    fn follow_today(&self) {
        let t = today(&self.ctx);
        let old = self.last_day.replace(t);
        let p = self.period.get();
        if t != old && p.contains(old) {
            self.period.set(Period::containing(p.mode, t));
        }
        self.sync_header();
    }

    /// 切换日 / 周 / 月时的锚点：当前期间包含今天就用今天，否则用期间第一天。
    fn anchor_for_mode(&self) -> Date {
        let p = self.period.get();
        let t = today(&self.ctx);
        if p.contains(t) { t } else { p.first }
    }

    fn navigate(&self, p: Period) {
        let t = today(&self.ctx);
        let p = if p.first > t {
            Period::containing(p.mode, t)
        } else {
            p
        };
        if p != self.period.get() {
            self.period.set(p);
            self.show_all.set(false);
        }
        self.sync_header();
        self.refresh();
    }

    /// 头部（期间文字、能否往后翻）不用等查询。
    fn sync_header(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let p = self.period.get();
        let t = today(&self.ctx);
        let d = ui.global::<ScreenData>();
        d.set_mode(p.mode.index());
        d.set_period_label(p.label(t).into());
        d.set_is_current(p.contains(t));
        d.set_can_next(p.next().first <= t);
    }

    fn refresh(&self) {
        let seq = self.seq.get() + 1;
        self.seq.set(seq);
        let job = data::Job {
            seq,
            period: self.period.get(),
            detail: self.detail.get(),
            day_start: self.ctx.config().day_start(),
            tz: self.ctx.config().record.time_zone(),
            pipe_name: self.ctx.pipe.name().to_string(),
        };
        let mut tx = self.tx.borrow_mut();
        let sender = tx.get_or_insert_with(|| spawn_worker(self.generation.get()));
        self.busy.set(true);
        if sender.send(job).is_err() {
            self.busy.set(false);
            // 后台线程意外退出：下次重新起一个
            *tx = None;
        }
    }

    fn open_app(&self, id: AppId) {
        let Some(ui) = self.ui.upgrade() else { return };
        let name = self
            .view
            .borrow()
            .apps
            .iter()
            .find(|r| r.app_id == id)
            .map(|r| r.name.clone())
            .unwrap_or_default();
        self.detail.set(Some(id));
        let d = ui.global::<ScreenData>();
        d.set_detail(ScreenDetail {
            app: self.app_row(&view::AppRow {
                app_id: id,
                name,
                ..Default::default()
            }),
            loading: true,
            ..Default::default()
        });
        d.set_detail_open(true);
        self.refresh();
    }

    fn close_app(&self) {
        self.detail.set(None);
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<ScreenData>().set_detail_open(false);
        }
    }

    fn app_row(&self, r: &view::AppRow) -> ScreenAppRow {
        let icon = self.icons.borrow().get(&r.app_id).cloned();
        convert::app_row(r, icon)
    }

    fn sync_rows(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let view = self.view.borrow();
        let rows = &view.apps;
        let n = if self.show_all.get() {
            rows.len()
        } else {
            rows.len().min(APPS_COLLAPSED)
        };
        let shown: Vec<ScreenAppRow> = rows[..n].iter().map(|r| self.app_row(r)).collect();
        let d = ui.global::<ScreenData>();
        // 大表收起或切换期间时只发一次重置通知，避免逐行移除触发连续的布局更新。
        if self.apps.row_count().saturating_sub(n) > APPS_COLLAPSED {
            self.apps.set_vec(shown);
        } else {
            super::sync_model(&self.apps, shown);
        }
        d.set_app_count(rows.len() as i32);
        d.set_show_all(self.show_all.get());
    }

    fn apply(&self, out: data::Output) {
        {
            let mut icons = self.icons.borrow_mut();
            for (id, px) in out.icons {
                if let Some((w, h, rgba)) = px {
                    let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&rgba, w, h);
                    icons.insert(id, Image::from_rgba8(buf));
                }
            }
        }
        if out.seq != self.seq.get() {
            return; // 期间已经又变了，等下一份
        }
        let Some(ui) = self.ui.upgrade() else { return };
        let d = ui.global::<ScreenData>();
        self.busy.set(false);
        convert::apply_view(&d, &out.view, &self.view.borrow());
        self.view.replace(out.view);
        self.sync_rows();
        if let Some(det) = &out.detail
            && self.detail.get() == Some(det.app_id)
        {
            let icon = self.icons.borrow().get(&det.app_id).cloned();
            d.set_detail(convert::detail(det, icon));
        }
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
        state.close_app();
    });
}

fn spawn_worker(generation: u64) -> mpsc::Sender<data::Job> {
    let (tx, rx) = mpsc::channel::<data::Job>();
    let spawned = std::thread::Builder::new()
        .name("screen-query".into())
        .spawn(move || {
            let mut worker = data::Worker::default();
            while let Ok(mut job) = rx.recv() {
                // 连续切换期间时只算最新的一次
                while let Ok(newer) = rx.try_recv() {
                    job = newer;
                }
                let out = worker.run(&job);
                let _ = slint::invoke_from_event_loop(move || {
                    STATE.with(|s| {
                        if let Some(state) = s.borrow().as_ref()
                            && state.generation.get() == generation
                        {
                            state.apply(out);
                        }
                    });
                });
            }
        });
    if let Err(e) = spawned {
        echo_core::log_error!("屏幕使用：启动查询线程失败：{e}");
    }
    tx
}
