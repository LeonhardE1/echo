//! 报告页（PRODUCT 2.5、ROADMAP 阶段 5 / 7）：周报、月报、年度回响。
//!
//! 入口：屏幕使用页的三个报告入口（`ScreenData.open-report`）、主页底部「上周周报已生成」
//! （`HomeData.open-report`）。进入后在后台线程查询（[`data`]），整理成一组竖版卡片（[`view`]）。
//! 默认显示长图版（[`long`]：一整页从上往下读完），也可以切到卡片版。
//! 「保存长图 / 保存为图片」走 `Echo.exe --render-report` 子进程离屏出图（[`render`]、[`export`]）。

mod cards;
mod data;
mod export;
mod long;
#[cfg(test)]
mod long_tests;
pub(super) mod period;
pub(crate) mod png_out;
pub mod render;
mod view;
mod view_charts;
#[cfg(test)]
mod view_tests;

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc;

use echo_core::daytime;
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use time::Date;

use crate::app::AppCtx;
use crate::{AppWindow, HomeData, Page, ReportCardData, ReportData, Router};
use period::ReportPeriod;
use render::RenderArgs;

/// 「保存为图片」导出什么。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Export {
    /// 长图版整页
    Long,
    /// 卡片版整组竖排
    Cards,
    /// 卡片版的第几张
    Card(usize),
}

struct ReportState {
    ui: slint::Weak<AppWindow>,
    ctx: Rc<AppCtx>,
    tx: RefCell<Option<mpsc::Sender<data::Job>>>,
    seq: Cell<u64>,
    period: Cell<ReportPeriod>,
    since: Cell<Option<Date>>,
    cards: Rc<VecModel<ReportCardData>>,
    saved: RefCell<Option<PathBuf>>,
}

thread_local! {
    static STATE: RefCell<Option<Rc<ReportState>>> = const { RefCell::new(None) };
}

fn with_state(f: impl FnOnce(&Rc<ReportState>)) {
    if let Some(s) = STATE.with(|s| s.borrow().clone()) {
        f(&s);
    }
}

fn today(ctx: &AppCtx) -> Date {
    daytime::logical_day(
        data::now_unix(),
        ctx.config().day_start(),
        &ctx.config().record.time_zone(),
    )
}

pub fn setup(ui: &AppWindow, ctx: &Rc<AppCtx>) {
    let state = Rc::new(ReportState {
        ui: ui.as_weak(),
        ctx: ctx.clone(),
        tx: RefCell::new(None),
        seq: Cell::new(0),
        period: Cell::new(ReportPeriod::latest(0, today(ctx))),
        since: Cell::new(None),
        cards: Rc::new(VecModel::default()),
        saved: RefCell::new(None),
    });
    STATE.with(|s| *s.borrow_mut() = Some(state.clone()));

    let d = ui.global::<ReportData>();
    d.set_cards(ModelRc::from(state.cards.clone()));
    d.on_prev(|| with_state(|s| s.navigate(s.period.get().prev())));
    d.on_next(|| {
        with_state(|s| {
            if s.period.get().can_next(today(&s.ctx)) {
                s.navigate(s.period.get().next());
            }
        });
    });
    d.on_save_all(|| with_state(|s| s.save(Export::Cards)));
    d.on_save_card(|i| {
        with_state(|s| {
            if let Ok(i) = usize::try_from(i) {
                s.save(Export::Card(i));
            }
        });
    });
    d.on_save_long(|| with_state(|s| s.save(Export::Long)));
    d.on_open_folder(|| {
        with_state(|s| {
            if let Some(p) = s.saved.borrow().as_deref() {
                export::reveal(p);
            }
        });
    });

    let weak = ui.as_weak();
    ui.global::<HomeData>().on_open_report(move || {
        if let Some(ui) = weak.upgrade() {
            open(&ui, 0, Page::Home);
        }
    });
}

/// 打开报告页：`kind` 0 周报 / 1 月报 / 2 年度回响，显示最近一期；`from` 是返回的目标页。
pub fn open(ui: &AppWindow, kind: i32, from: Page) {
    with_state(|s| {
        let d = ui.global::<ReportData>();
        d.set_back_page(from);
        d.set_back_text(
            if from == Page::Home {
                "主页"
            } else {
                "屏幕使用"
            }
            .into(),
        );
        s.navigate(ReportPeriod::latest(kind, today(&s.ctx)));
    });
    ui.global::<Router>().invoke_go(Page::Report);
}

impl ReportState {
    fn navigate(&self, p: ReportPeriod) {
        let Some(ui) = self.ui.upgrade() else { return };
        self.period.set(p);
        let d = ui.global::<ReportData>();
        d.set_notice("".into());
        self.sync_header(&ui);
        let today = today(&self.ctx);
        // 新的期间：还在路上的旧查询结果一律作废
        let seq = self.seq.get() + 1;
        self.seq.set(seq);
        if p.is_locked(today) {
            self.cards.set_vec(Vec::new());
            d.set_locked(true);
            d.set_loading(false);
            d.set_empty_title(format!("{} 年度回响 12 月 15 日开放", p.first().year()).into());
            d.set_empty_text("这一年还没走完，到时候我们一起回头看看".into());
            return;
        }
        d.set_locked(false);
        d.set_loading(true);
        let job = data::Job {
            seq,
            period: p,
            day_start: self.ctx.config().day_start(),
            tz: self.ctx.config().record.time_zone(),
            today,
        };
        let mut tx = self.tx.borrow_mut();
        let sender = tx.get_or_insert_with(|| data::spawn_worker(deliver));
        if sender.send(job).is_err() {
            *tx = None;
            d.set_loading(false);
        }
    }

    fn sync_header(&self, ui: &AppWindow) {
        let p = self.period.get();
        let today = today(&self.ctx);
        let d = ui.global::<ReportData>();
        d.set_kind(p.kind_index());
        d.set_title(p.title().into());
        d.set_period_label(p.label(today).into());
        d.set_can_prev(p.can_prev(self.since.get()));
        d.set_can_next(p.can_next(today));
    }

    fn apply(&self, out: data::Output) {
        if out.seq != self.seq.get() {
            return; // 用户已经翻到别的期间了
        }
        let Some(ui) = self.ui.upgrade() else { return };
        let d = ui.global::<ReportData>();
        let p = self.period.get();
        let loaded = out.loaded;
        if let Some(l) = &loaded {
            self.since.set(l.since);
        }
        self.sync_header(&ui);
        match loaded.filter(|l| l.has_data) {
            Some(l) => {
                if let Some(long) = l.long {
                    d.set_long(cards::long_to_slint(long, &l.icons));
                }
                self.cards
                    .set_vec(l.cards.into_iter().map(cards::to_slint).collect::<Vec<_>>());
            }
            None => {
                self.cards.set_vec(Vec::new());
                d.set_empty_title(format!("{}还没有记录", p.kind().noun()).into());
                let before = self.since.get().is_none_or(|s| p.last() < s);
                d.set_empty_text(
                    if before {
                        "那时候我们可能还没认识，换一期看看吧"
                    } else {
                        "那段时间电脑可能在休息，换一期看看吧"
                    }
                    .into(),
                );
            }
        }
        d.set_loading(false);
    }

    /// 保存为图片：长图版整页、卡片版整组，或者单张卡片。
    fn save(self: &Rc<Self>, what: Export) {
        let Some(ui) = self.ui.upgrade() else { return };
        let d = ui.global::<ReportData>();
        if d.get_saving() || self.cards.row_count() == 0 {
            return;
        }
        let p = self.period.get();
        let mut name = p.file_stem();
        let card = match what {
            Export::Card(i) => {
                let eyebrow = self.cards.row_data(i).map(|c| c.eyebrow.to_string());
                name = format!("{name} {}", eyebrow.unwrap_or_else(|| (i + 1).to_string()));
                Some(i)
            }
            Export::Long => {
                name = format!("{name} 长图");
                None
            }
            Export::Cards => None,
        };
        let Some(out) = export::choose_path(crate::window::hwnd(), &format!("{name}.png")) else {
            return;
        };
        let appearance = self.ctx.config().appearance.clone();
        let args = RenderArgs {
            period: p,
            out: out.clone(),
            dark: crate::theme::resolve_dark(appearance.theme),
            accent: appearance.accent,
            card,
            long: what == Export::Long,
        };
        d.set_saving(true);
        d.set_notice("".into());
        let spawned = std::thread::Builder::new()
            .name("report-export".into())
            .spawn(move || {
                let result = export::render(&args);
                let _ = slint::invoke_from_event_loop(move || {
                    with_state(|s| s.saved_done(out, result));
                });
            });
        if let Err(e) = spawned {
            self.saved_done(PathBuf::new(), Err(format!("启动导出线程失败：{e}")));
        }
    }

    fn saved_done(&self, out: PathBuf, result: Result<(), String>) {
        let Some(ui) = self.ui.upgrade() else { return };
        let d = ui.global::<ReportData>();
        d.set_saving(false);
        match result {
            Ok(()) => {
                let name = out
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                d.set_notice(format!("已保存为「{name}」").into());
                d.set_notice_ok(true);
                *self.saved.borrow_mut() = Some(out);
            }
            Err(e) => {
                echo_core::log_error!("报告：保存图片失败：{e}");
                d.set_notice("没能保存图片，换个位置再试试".into());
                d.set_notice_ok(false);
            }
        }
    }
}

/// 后台线程把结果送回界面线程。返回 false 表示事件循环已经结束。
fn deliver(out: data::Output) -> bool {
    slint::invoke_from_event_loop(move || with_state(|s| s.apply(out))).is_ok()
}
