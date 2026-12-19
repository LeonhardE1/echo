//! 键盘统计页的后台查询线程：只读数据库查所选期间的汇总，再通过管道向 daemon 要未落盘的增量并合并。
//!
//! 跑在专用线程上（数据库连接也归它所有），界面线程不会被查询或管道超时卡住。

use std::collections::HashMap;

use echo_core::daytime::{self, ConfiguredTz, DayStart, TimeZone};
use echo_core::ipc::LiveDelta;
use echo_core::model::TimeRange;
use echo_core::stats::{self, KeyboardSummary, MouseSummary};
use echo_core::{Db, stats::keyboard::to_heat};
use time::Date;

use super::view::{self, KeyboardView, Period};
use crate::ipc_client;

/// 一次刷新请求（界面线程发出）。
pub struct Job {
    pub period: Period,
    pub day_start: DayStart,
    pub tz: ConfiguredTz,
    pub pipe_name: String,
}

pub struct Output {
    pub period: Period,
    pub view: KeyboardView,
}

#[derive(Default)]
pub struct Worker {
    db: Option<Db>,
}

use crate::clock::now_unix;

/// 期间的首尾逻辑日（周从周一开始；周、月包含今天之后的日子，没有数据而已）。
pub fn period_days(period: Period, today: Date) -> (Date, Date) {
    match period {
        Period::Today => (today, today),
        Period::Week => {
            let days = daytime::week_days(today);
            (days[0], days[6])
        }
        Period::Month => daytime::month_bounds(today),
    }
}

fn empty_summary(range: TimeRange) -> KeyboardSummary {
    KeyboardSummary {
        range,
        total_keys: 0,
        keys: Vec::new(),
        shortcuts: Vec::new(),
        hourly: [0; 24],
        mouse: MouseSummary::default(),
    }
}

/// 把 daemon 内存里还没落盘的部分合并进汇总。
pub fn merge_delta(
    s: &mut KeyboardSummary,
    d: &LiveDelta,
    first: Date,
    last: Date,
    tz: &dyn TimeZone,
) {
    let range = s.range;
    let input = d.input_in(range);
    s.total_keys += input.keys;
    s.mouse.lclick += input.lclick;
    s.mouse.rclick += input.rclick;
    s.mouse.mclick += input.mclick;
    s.mouse.scroll += input.scroll;
    s.mouse.mouse_mm += input.mouse_mm;

    let in_range: Vec<_> = d
        .key_hours
        .iter()
        .filter(|k| range.contains(k.hour_ts) && k.count > 0)
        .collect();
    if !in_range.is_empty() {
        let mut counts: HashMap<u16, i64> = s.keys.iter().map(|k| (k.vk, k.count)).collect();
        for k in &in_range {
            *counts.entry(k.vk).or_default() += k.count;
            s.hourly[usize::from(daytime::local_hour(k.hour_ts, tz))] += k.count;
        }
        let mut list: Vec<(u16, i64)> = counts.into_iter().collect();
        list.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        s.keys = to_heat(&list);
    }

    let mut added = false;
    for sc in &d.shortcuts {
        let Some(day) = daytime::parse_day_key(&sc.day) else {
            continue;
        };
        if day < first || day > last || sc.count <= 0 {
            continue;
        }
        added = true;
        match s.shortcuts.iter_mut().find(|(c, _)| *c == sc.combo) {
            Some(row) => row.1 += sc.count,
            None => s.shortcuts.push((sc.combo.clone(), sc.count)),
        }
    }
    if added {
        s.shortcuts
            .sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    }
}

impl Worker {
    fn db(&mut self) -> Option<&Db> {
        if self.db.is_none() {
            let path = echo_core::paths::db_path().ok().filter(|p| p.exists())?;
            match Db::open_readonly(&path) {
                Ok(db) => self.db = Some(db),
                Err(e) => {
                    echo_core::log_warn!("键盘统计：打开数据库失败：{e}");
                    return None;
                }
            }
        }
        self.db.as_ref()
    }

    pub fn run(&mut self, job: &Job) -> Output {
        let tz = job.tz;
        let start = job.day_start;

        let db = self.db();
        let (_snapshot, _, delta) = ipc_client::live_snapshot(db, &job.pipe_name);
        let now = delta.as_ref().map_or_else(now_unix, |d| {
            // 模拟日期时不用 daemon 的实时时间顶替
            if crate::clock::simulated() {
                now_unix()
            } else {
                d.now.max(now_unix())
            }
        });
        let today = daytime::logical_day(now, start, &tz);
        let (first, last) = period_days(job.period, today);

        let queried = db.and_then(|db| {
            stats::keyboard_summary(db.conn(), first, last, start, &tz)
                .map_err(|e| echo_core::log_warn!("键盘统计：查询失败：{e}"))
                .ok()
        });
        let mut summary = queried.unwrap_or_else(|| {
            empty_summary(TimeRange::from(daytime::days_range(
                first, last, start, &tz,
            )))
        });
        if let Some(d) = &delta {
            merge_delta(&mut summary, d, first, last, &tz);
        }

        Output {
            period: job.period,
            view: view::build(job.period, today, first, last, &summary),
        }
    }
}
