//! 报告的查询：界面里在后台线程做（一年的数据也不卡界面），`--render-report` 子进程直接调 [`load`]。
//!
//! 两边用同一个函数，保证导出的图片和界面上看到的一模一样。

use std::sync::mpsc;

use echo_core::daytime::{self, ConfiguredTz, DayStart};
use echo_core::{Db, report, stats};
use time::Date;

use super::long::{self, Long, LongInputs};
use super::period::ReportPeriod;
use super::view::{self, Card, Inputs};

pub struct Loaded {
    pub cards: Vec<Card>,
    /// 长图版（没有数据时为 `None`）
    pub long: Option<Long>,
    /// 长图里排行应用的图标（PNG 原始字节；在界面线程解码，`slint::Image` 不能跨线程）
    pub icons: Vec<(echo_core::model::AppId, Vec<u8>)>,
    pub has_data: bool,
    /// 最早一条记录所在的逻辑日（没有任何记录时为 `None`）
    pub since: Option<Date>,
}

/// 查一期报告并整理成卡片。
pub fn load(
    db: &Db,
    period: ReportPeriod,
    start: DayStart,
    today: Date,
    tz: ConfiguredTz,
) -> echo_core::db::Result<Loaded> {
    let conn = db.conn();
    let since = stats::together_since(conn)?.map(|ts| daytime::logical_day(ts, start, &tz));
    let r = match period {
        ReportPeriod::Week(monday) => report::weekly_report(conn, monday, start, &tz)?,
        ReportPeriod::Month(y, m) => report::monthly_report(conn, y, m, start, &tz)?,
        ReportPeriod::Year(y) => report::yearly_report(conn, y, start, &tz)?,
    };
    let latest_pos = r
        .latest_use
        .map(|l| daytime::secs_since_day_start(l.ts - 1, start, &tz) as f64 / 86_400.0);
    let has_data = view::has_data(&r);
    if !has_data {
        return Ok(Loaded {
            cards: Vec::new(),
            long: None,
            icons: Vec::new(),
            has_data,
            since,
        });
    }
    let cards = view::build(&Inputs {
        report: &r,
        period,
        today,
        since,
        latest_pos,
        day_start: start,
    });
    let extras = report::report_extras(conn, &r, start, &tz)?;
    let long = long::build(&LongInputs {
        tz: &tz,
        report: &r,
        extras: &extras,
        period,
        today,
        since,
        day_start: start,
    });
    let mut icons = Vec::new();
    for a in &extras.ranking {
        if let Some(png) = db.app_icon(a.app_id)? {
            icons.push((a.app_id, png));
        }
    }
    Ok(Loaded {
        cards,
        long: Some(long),
        icons,
        has_data,
        since,
    })
}

pub fn open_db() -> Option<Db> {
    let path = echo_core::paths::db_path().ok()?;
    match Db::open_readonly(&path) {
        Ok(db) => Some(db),
        Err(e) => {
            echo_core::log_warn!("报告：打开数据库失败：{e}");
            None
        }
    }
}

pub struct Job {
    pub seq: u64,
    pub period: ReportPeriod,
    pub day_start: DayStart,
    pub tz: ConfiguredTz,
    pub today: Date,
}

pub struct Output {
    pub seq: u64,
    /// `None`：还没有数据库（daemon 还没建库）或查询失败，按「没有记录」显示
    pub loaded: Option<Loaded>,
}

/// 起后台线程：串行处理（积压时只做最新的一次），结果交给 `deliver`（在后台线程调用）。
pub fn spawn_worker(deliver: fn(Output) -> bool) -> mpsc::Sender<Job> {
    let (tx, rx) = mpsc::channel::<Job>();
    let spawned = std::thread::Builder::new()
        .name("report-data".into())
        .spawn(move || {
            let mut db: Option<Db> = None;
            while let Ok(mut job) = rx.recv() {
                while let Ok(newer) = rx.try_recv() {
                    job = newer;
                }
                if db.is_none() {
                    db = open_db();
                }
                let loaded = db.as_ref().and_then(|db| {
                    load(db, job.period, job.day_start, job.today, job.tz)
                        .map_err(|e| echo_core::log_error!("报告：查询失败：{e}"))
                        .ok()
                });
                if !deliver(Output {
                    seq: job.seq,
                    loaded,
                }) {
                    break; // 事件循环已经结束
                }
            }
        });
    if let Err(e) = spawned {
        echo_core::log_error!("报告：启动后台查询线程失败：{e}");
    }
    tx
}

pub use crate::clock::now_unix;
