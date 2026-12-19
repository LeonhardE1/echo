//! 主页的后台查询线程：只读数据库查今日汇总 + 通过管道向 daemon 要未落盘的增量，合并后整理成 [`HomeView`]。
//!
//! 跑在专用线程上（数据库连接也归它所有），界面线程不会被查询或管道超时卡住。
//! 结果里的图标是解码好的 RGBA 像素，界面线程再转成 `slint::Image`。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use echo_core::convert::format_duration;
use echo_core::convert::lines::{self, DailyContext, TimeOfDay};
use echo_core::daytime::{self, ConfiguredTz, DayStart, TimeZone};
use echo_core::ipc::LiveDelta;
use echo_core::model::{AppId, DaySummary, DayTotal, TimeRange};
use echo_core::{Db, stats};

use super::view::{self, HomeView, Inputs, TOP_N};
use crate::ipc_client;
use crate::pages::report::period::ReportPeriod;

/// 一次刷新请求（界面线程发出）。
pub struct Job {
    pub refresh_report: bool,
    pub day_start: DayStart,
    pub tz: ConfiguredTz,
    pub pipe_name: String,
}

/// 解码好的图标（宽、高、RGBA 非预乘）；`None` 表示这个应用没有图标或解不出来。
pub type IconPixels = Option<(u32, u32, Vec<u8>)>;

pub struct Output {
    pub view: HomeView,
    pub report: Option<String>,
    /// 本次新出现的应用图标（每个应用只发一次）
    pub icons: Vec<(AppId, IconPixels)>,
}

#[derive(Default)]
pub struct Worker {
    db: Option<Db>,
    /// 进入首页时重查上周报告，定时刷新时复用。
    report: Option<(ReportPeriod, DayStart, Option<String>)>,
    names: HashMap<AppId, String>,
    icons_sent: HashSet<AppId>,
    /// 「今日一句」按（逻辑日、时段、是否有数据）固定下来，避免每 5 秒换一句
    line: Option<(String, TimeOfDay, bool, String)>,
}

use crate::clock::now_unix;

/// 没有数据库时（daemon 刚装好还没建库）的空汇总，仍然可以合并实时增量。
fn empty_summary(now: i64, start: DayStart, tz: &dyn TimeZone) -> DaySummary {
    let day = daytime::logical_day(now, start, tz);
    let range = |d| TimeRange::from(daytime::day_range(d, start, tz));
    DaySummary {
        day,
        range: range(day),
        screen_secs: 0,
        timeline: Vec::new(),
        apps: Vec::new(),
        input: Default::default(),
        week: daytime::week_days(day)
            .iter()
            .map(|&d| DayTotal {
                day: d,
                range: range(d),
                secs: 0,
            })
            .collect(),
    }
}

fn db_path() -> Option<PathBuf> {
    echo_core::paths::db_path().ok().filter(|p| p.exists())
}

impl Worker {
    fn db(&mut self) -> Option<&Db> {
        if self.db.is_none() {
            let path = db_path()?;
            match Db::open_readonly(&path) {
                Ok(db) => self.db = Some(db),
                Err(e) => {
                    echo_core::log_warn!("主页：打开数据库失败：{e}");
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
        let (snapshot, daemon_running, delta) = ipc_client::live_snapshot(db, &job.pipe_name);
        let now = delta.as_ref().map_or_else(now_unix, |d| {
            // 模拟日期时不用 daemon 的实时时间顶替
            if crate::clock::simulated() {
                now_unix()
            } else {
                d.now.max(now_unix())
            }
        });
        let queried = db.and_then(|db| Self::query(db, now, start, &tz, delta.as_ref()));
        drop(snapshot);
        if queried.is_none() {
            self.db = None;
        }
        let (mut summary, yesterday, days_together) = match queried {
            Some(q) => q,
            None => (empty_summary(now, start, &tz), None, 1),
        };
        if let Some(d) = &delta {
            d.merge_into(&mut summary);
        }

        let mut needed: Vec<AppId> = summary.top_apps(TOP_N).iter().map(|a| a.app_id).collect();
        needed.extend(summary.timeline.iter().map(|t| t.app_id));
        self.load_names(&needed);
        let icons = self.load_icons(summary.top_apps(TOP_N).iter().map(|a| a.app_id));

        let tod = TimeOfDay::at(now, &tz);
        let has_data = summary.screen_secs > 0 || !summary.input.is_zero();
        let bobo_line = self.bobo_line(&summary, tod, has_data, days_together);

        let view = view::build(&Inputs {
            now,
            day_start: start,
            tz: &tz,
            summary: &summary,
            yesterday_same_time: yesterday,
            days_together,
            daemon_running,
            names: &self.names,
            bobo_line,
        });
        if job.refresh_report {
            self.report = None;
        }
        let report = self.weekly_report(summary.day, start, &tz);
        Output {
            view,
            icons,
            report,
        }
    }

    /// 统计上周时长可能遍历大量历史记录，不在首页首次绘制前同步执行。
    fn weekly_report(
        &mut self,
        today: time::Date,
        start: DayStart,
        tz: &dyn TimeZone,
    ) -> Option<String> {
        let p = ReportPeriod::latest(0, today);
        if let Some((week, day_start, text)) = &self.report
            && *week == p
            && *day_start == start
        {
            return text.clone();
        }
        let range = daytime::days_range(p.first(), p.last(), start, tz);
        let secs = stats::screen_secs(self.db.as_ref()?.conn(), range.into()).ok()?;
        let text =
            (secs > 0).then(|| format!("{} · 屏幕时间 {}", p.label(today), format_duration(secs)));
        self.report = Some((p, start, text.clone()));
        text
    }

    /// 查库：今日汇总、昨天同一时间的时长、相处天数。数据库不可用时返回 `None`。
    fn query(
        db: &Db,
        now: i64,
        start: DayStart,
        tz: &dyn TimeZone,
        delta: Option<&LiveDelta>,
    ) -> Option<(DaySummary, Option<i64>, i64)> {
        let conn = db.conn();
        let today = daytime::logical_day(now, start, tz);
        let result = (|| -> echo_core::db::Result<_> {
            let summary = stats::day_summary(conn, today, start, tz)?;

            let unflushed = |r: TimeRange| delta.map_or(0, |d| d.focus_secs_in(r));
            let yday = TimeRange::from(daytime::day_range(daytime::prev_day(today), start, tz));
            let full = stats::screen_secs(conn, yday)? + unflushed(yday);
            let yesterday = if full > 0 {
                let elapsed = (now - summary.range.start).clamp(0, yday.len());
                let same = TimeRange::new(yday.start, yday.start + elapsed);
                Some(stats::screen_secs(conn, same)? + unflushed(same))
            } else {
                None
            };

            let days = stats::days_together(conn, now, start, tz)?;
            Ok((summary, yesterday, days))
        })();
        match result {
            Ok(r) => Some(r),
            Err(e) => {
                echo_core::log_warn!("主页：查询失败：{e}");
                None
            }
        }
    }

    /// 有不认识的应用 id 时重新读一次应用表（不含图标，很快）。
    fn load_names(&mut self, ids: &[AppId]) {
        if ids.iter().all(|id| self.names.contains_key(id)) {
            return;
        }
        let Some(db) = self.db() else { return };
        match db.apps() {
            Ok(apps) => {
                self.names = apps.iter().map(|a| (a.id, a.label().to_string())).collect();
            }
            Err(e) => echo_core::log_warn!("主页：读取应用列表失败：{e}"),
        }
    }

    fn load_icons(&mut self, ids: impl Iterator<Item = AppId>) -> Vec<(AppId, IconPixels)> {
        let ids: Vec<AppId> = ids.filter(|id| !self.icons_sent.contains(id)).collect();
        if ids.is_empty() {
            return Vec::new();
        }
        let Some(db) = self.db() else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let px = db
                .app_icon(id)
                .ok()
                .flatten()
                .and_then(|png| super::png::decode_rgba(&png));
            out.push((id, px));
        }
        for (id, _) in &out {
            self.icons_sent.insert(*id);
        }
        out
    }

    fn bobo_line(
        &mut self,
        s: &DaySummary,
        tod: TimeOfDay,
        has_data: bool,
        days_together: i64,
    ) -> String {
        let key = daytime::day_key(s.day);
        if let Some((day, t, d, line)) = &self.line
            && (day, *t, *d) == (&key, tod, has_data)
        {
            return line.clone();
        }
        let ctx = DailyContext {
            day: Some(s.day),
            screen_secs: s.screen_secs,
            input: s.input,
            top_app: s
                .top_apps(1)
                .first()
                .map(|a| view::app_name(&self.names, a.app_id)),
            days_together,
        };
        let line = lines::bobo_daily_line(&ctx, tod);
        self.line = Some((key, tod, has_data, line.clone()));
        line
    }
}
