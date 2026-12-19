//! 提醒的纯逻辑状态机（PRODUCT 2.4），给 daemon 的调度器用。
//!
//! daemon 每隔一会儿（建议 30–60 秒，以及状态变化时）调用 [`ReminderState::tick`]，传入「用户在不在」
//! 和免打扰相关的布尔值，拿回要弹出的提醒（[`Decision::Show`]）或被推迟的提醒（[`Decision::Defer`]）。
//! 状态可序列化，用 [`ReminderState::save`] / [`ReminderState::load`] 存在 meta 里，daemon 重启后接着算。
//!
//! 仪式（早安 / 收工）的判定在 [`ritual`]，文案在 [`copy`]。

pub mod card;
pub mod copy;
pub mod ritual;
mod snooze;
mod usage;

pub use snooze::{DEFAULT_SNOOZE_MINUTES, MAX_SNOOZE_MINUTES, SnoozeKind, Snoozed};
pub use usage::app_usage_by_exe;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::daytime::{self, TimeZone};
use crate::db::Result;

/// meta 里保存提醒状态的键。
pub const META_STATE: &str = "reminder.state";
/// 历史记录最多保留多少条。
pub const HISTORY_LIMIT: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum ReminderKind {
    /// 久坐：已经连续活跃了 `minutes` 分钟
    Sedentary { minutes: u32 },
    /// 护眼 20-20-20
    EyeCare,
    /// 深夜：过了 `after` 仍在使用（`after` 是 `HH:MM`）
    LateNight { after: String },
    /// 应用额度：`percent` 是 80 或 100
    AppLimit {
        exe_name: String,
        limit_minutes: u32,
        used_minutes: u32,
        percent: u8,
    },
}

impl ReminderKind {
    /// 同一类提醒（推迟队列去重用）。
    fn slot(&self) -> String {
        match self {
            ReminderKind::Sedentary { .. } => "sedentary".into(),
            ReminderKind::EyeCare => "eye".into(),
            ReminderKind::LateNight { .. } => "late_night".into(),
            ReminderKind::AppLimit {
                exe_name, percent, ..
            } => format!("limit:{}:{percent}", exe_name.to_lowercase()),
        }
    }
}

/// 免打扰输入，由 daemon 检测后传入。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DndInput {
    /// 前台全屏（视频、游戏）
    pub fullscreen: bool,
    /// 演示模式（`QUNS_PRESENTATION_MODE` 等）
    pub presentation: bool,
    /// 系统「专注」模式
    pub focus_assist: bool,
}

/// 一次调度输入。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tick<'a> {
    pub now: i64,
    /// 用户在场（没有离开、没锁屏、没暂停记录）
    pub active: bool,
    /// 不在场时，用户真正离开的时间（最后一次输入）；`None` 按 `now` 算
    pub away_since: Option<i64>,
    pub dnd: DndInput,
    /// 今天（逻辑日）各应用的使用秒数：(exe 名, 秒)，应用额度用
    pub app_usage_today: &'a [(String, i64)],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// 现在弹出
    Show(ReminderKind),
    /// 免打扰中，先推迟（状态里会记住，稍后在不打扰时弹出，超过 `dnd.max_defer_minutes` 作废）
    Defer(ReminderKind),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    pub kind: ReminderKind,
    pub due_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub ts: i64,
    pub kind: ReminderKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitFired {
    pub day: String,
    pub exe_name: String,
    pub percent: u8,
}

/// 全部提醒状态（可序列化）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReminderState {
    /// 当前连续活跃段的起点
    pub active_since: Option<i64>,
    /// 离开的起点（还没回来）
    pub away_since: Option<i64>,
    pub last_tick: Option<i64>,
    /// 久坐计时的起点（活跃开始或上次久坐提醒）
    pub sedentary_anchor: Option<i64>,
    /// 护眼计时的起点
    pub eye_anchor: Option<i64>,
    /// 已经提醒过深夜的逻辑日
    pub late_night_day: Option<String>,
    /// 今天已经提醒过的应用额度
    pub limits_fired: Vec<LimitFired>,
    /// 被推迟的提醒
    pub pending: Vec<Pending>,
    /// 最近弹出的提醒（新的在后），通知管理页的「历史记录」
    pub history: Vec<HistoryEntry>,
    /// 「稍后提醒」：到点且用户在场时再弹一次（见 [`ReminderState::snooze`]）
    pub snoozed: Vec<Snoozed>,
}

/// `[after, day_start)`（本地时间，可跨午夜）内算「深夜」。
fn in_late_window(secs_of_day: i64, after_secs: i64, day_start_secs: i64) -> bool {
    use std::cmp::Ordering::*;
    match after_secs.cmp(&day_start_secs) {
        Less => (after_secs..day_start_secs).contains(&secs_of_day),
        Greater => secs_of_day >= after_secs || secs_of_day < day_start_secs,
        Equal => false,
    }
}

impl ReminderState {
    pub fn load(conn: &Connection) -> Result<Self> {
        let v: Option<String> = rusqlite::OptionalExtension::optional(conn.query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [META_STATE],
            |r| r.get(0),
        ))?;
        Ok(v.and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default())
    }

    pub fn save(&self, conn: &Connection) -> Result<()> {
        let json = serde_json::to_string(self).unwrap_or_default();
        conn.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [META_STATE, json.as_str()],
        )?;
        Ok(())
    }

    /// 休息够了：重新开始计时，并丢掉还没弹出的久坐 / 护眼提醒。
    fn reset_activity(&mut self, at: i64) {
        self.active_since = Some(at);
        self.sedentary_anchor = Some(at);
        self.eye_anchor = Some(at);
        self.snoozed.retain(|s| s.kind == SnoozeKind::LateNight);
        self.pending.retain(|p| {
            !matches!(
                p.kind,
                ReminderKind::Sedentary { .. } | ReminderKind::EyeCare
            )
        });
    }

    /// 推进状态机，返回这一刻要做的决定。
    pub fn tick(&mut self, t: &Tick<'_>, cfg: &Config, tz: &dyn TimeZone) -> Vec<Decision> {
        let now = t.now;
        let rem = &cfg.reminders;
        let break_secs = i64::from(rem.sedentary.break_minutes.max(1)) * 60;
        let mut due: Vec<ReminderKind> = Vec::new();

        // 长时间没有 tick（睡眠、daemon 重启）等同于离开
        if let Some(last) = self.last_tick
            && now - last >= break_secs
            && self.away_since.is_none()
        {
            self.away_since = Some(last);
        }
        self.last_tick = Some(now);

        if t.active {
            if let Some(a) = self.away_since.take()
                && now - a >= break_secs
            {
                self.reset_activity(now);
            }
            if self.active_since.is_none() {
                self.reset_activity(now);
            }
            let sed = &rem.sedentary;
            if sed.enabled && sed.minutes > 0 {
                let anchor = self.sedentary_anchor.unwrap_or(now);
                if now - anchor >= i64::from(sed.minutes) * 60 {
                    let minutes = ((now - self.active_since.unwrap_or(anchor)) / 60) as u32;
                    due.push(ReminderKind::Sedentary { minutes });
                    self.sedentary_anchor = Some(now);
                }
            }
            if rem.eye.enabled && rem.eye.interval_minutes > 0 {
                let anchor = self.eye_anchor.unwrap_or(now);
                if now - anchor >= i64::from(rem.eye.interval_minutes) * 60 {
                    due.push(ReminderKind::EyeCare);
                    self.eye_anchor = Some(now);
                }
            }
            let ln = &rem.late_night;
            let start = cfg.day_start();
            if ln.enabled
                && in_late_window(
                    daytime::local_secs_of_day(now, tz),
                    i64::from(ln.after.minutes_of_day()) * 60,
                    start.secs(),
                )
            {
                let day = daytime::day_key(daytime::logical_day(now, start, tz));
                if self.late_night_day.as_deref() != Some(day.as_str()) {
                    self.late_night_day = Some(day);
                    due.push(ReminderKind::LateNight {
                        after: ln.after.to_string(),
                    });
                }
            }
            due.extend(self.take_due_snoozes(now, cfg, tz));
        } else {
            let since = t.away_since.unwrap_or(now).min(now);
            let a = self.away_since.get_or_insert(since);
            *a = (*a).min(since);
            if now - *a >= break_secs {
                self.active_since = None;
            }
        }

        due.extend(self.check_limits(t, cfg, tz));
        self.decide(due, t, cfg, tz)
    }

    fn check_limits(&mut self, t: &Tick<'_>, cfg: &Config, tz: &dyn TimeZone) -> Vec<ReminderKind> {
        let day = daytime::day_key(daytime::logical_day(t.now, cfg.day_start(), tz));
        self.limits_fired.retain(|f| f.day == day);
        let mut out = Vec::new();
        for limit in
            cfg.reminders.app_limits.iter().filter(|l| {
                l.enabled && l.minutes_per_day > 0 && !cfg.record.is_excluded(&l.exe_name)
            })
        {
            let used: i64 = t
                .app_usage_today
                .iter()
                .filter(|(exe, _)| exe.trim().eq_ignore_ascii_case(limit.exe_name.trim()))
                .map(|(_, s)| *s)
                .sum();
            let limit_secs = i64::from(limit.minutes_per_day) * 60;
            let reached: Option<u8> = if used >= limit_secs {
                Some(100)
            } else if used * 100 >= limit_secs * 80 {
                Some(80)
            } else {
                None
            };
            let Some(pct) = reached else { continue };
            let fired = |p: u8, v: &[LimitFired]| {
                v.iter()
                    .any(|f| f.percent == p && f.exe_name.eq_ignore_ascii_case(&limit.exe_name))
            };
            if fired(pct, &self.limits_fired) {
                continue;
            }
            // 一下子到了 100%：80% 那次就不补了
            for p in [80u8, 100].into_iter().filter(|&p| p <= pct) {
                if !fired(p, &self.limits_fired) {
                    self.limits_fired.push(LimitFired {
                        day: day.clone(),
                        exe_name: limit.exe_name.clone(),
                        percent: p,
                    });
                }
            }
            out.push(ReminderKind::AppLimit {
                exe_name: limit.exe_name.clone(),
                limit_minutes: limit.minutes_per_day,
                used_minutes: (used / 60) as u32,
                percent: pct,
            });
        }
        out
    }

    /// 免打扰判定：打扰不了就进推迟队列；能打扰时把队列里还没过期的一起弹出。
    fn decide(
        &mut self,
        due: Vec<ReminderKind>,
        t: &Tick<'_>,
        cfg: &Config,
        tz: &dyn TimeZone,
    ) -> Vec<Decision> {
        let dnd = &cfg.dnd;
        let minute = (daytime::local_secs_of_day(t.now, tz) / 60) as u32;
        let blocked = (dnd.when_fullscreen && (t.dnd.fullscreen || t.dnd.presentation))
            || (dnd.follow_focus_assist && t.dnd.focus_assist)
            || dnd.in_quiet_hours(minute)
            || !t.active;
        let max_defer = i64::from(dnd.max_defer_minutes) * 60;
        // 切换时区或名单后，免打扰期间积压的提醒可能已经不适用。
        self.pending.retain(|p| {
            if t.now - p.due_at > max_defer {
                return false;
            }
            match &p.kind {
                ReminderKind::LateNight { .. } => in_late_window(
                    i64::from(minute) * 60,
                    i64::from(cfg.reminders.late_night.after.minutes_of_day()) * 60,
                    cfg.day_start().secs(),
                ),
                ReminderKind::AppLimit { exe_name, .. } => !cfg.record.is_excluded(exe_name),
                _ => true,
            }
        });
        let mut out = Vec::new();
        if blocked {
            for kind in due {
                // 同一类只留最新的一条
                let slot = kind.slot();
                self.pending.retain(|p| p.kind.slot() != slot);
                self.pending.push(Pending {
                    kind: kind.clone(),
                    due_at: t.now,
                });
                out.push(Decision::Defer(kind));
            }
            return out;
        }
        let mut show: Vec<ReminderKind> = self.pending.drain(..).map(|p| p.kind).collect();
        for kind in due {
            let slot = kind.slot();
            show.retain(|k| k.slot() != slot);
            show.push(kind);
        }
        for kind in show {
            self.history.push(HistoryEntry {
                ts: t.now,
                kind: kind.clone(),
            });
            out.push(Decision::Show(kind));
        }
        let extra = self.history.len().saturating_sub(HISTORY_LIMIT);
        self.history.drain(..extra);
        out
    }
}

#[cfg(test)]
mod tests;
