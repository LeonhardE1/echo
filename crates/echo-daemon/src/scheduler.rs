//! 提醒调度：每分钟（以及锁屏 / 解锁 / 唤醒时）推进 echo-core 的 [`ReminderState`]，
//! 把要弹的提醒发成 Toast 并记进通知历史。
//!
//! - 状态每次 tick 后存进 meta（`reminder.state`），daemon 重启后接着算；
//! - 免打扰：`dnd::query()`（全屏 / 演示 / 游戏）+ 配置里的安静时段，由 `ReminderState` 推迟；
//! - 暂停记录期间照常推进（按「不在场」处理），但不弹任何提醒，推迟队列也清空；
//! - 应用额度需要各应用今日时长：落盘后才重新查库（`app_usage_by_exe`，只查配置了额度的 exe），
//!   再加上内存里还没落盘的前台区间。没有启用的额度时完全不查。

use echo_core::config::Config;
use echo_core::daytime;
use echo_core::ipc::uri::EchoUri;
use echo_core::model::TimeRange;
use echo_core::notifications as nk;
use echo_core::reminder::copy::reminder_message;
use echo_core::reminder::{
    DEFAULT_SNOOZE_MINUTES, Decision, ReminderKind, ReminderState, SnoozeKind, Tick,
    app_usage_by_exe,
};

use crate::app::Daemon;
use crate::appinfo::file_name;
use crate::dnd;
use crate::toast::{Action, Toast};

/// 落盘后才失效的「已落盘部分」缓存。
struct UsageCache {
    range: TimeRange,
    flush: Option<i64>,
    names: Vec<String>,
    rows: Vec<(String, i64)>,
}

#[derive(Default)]
pub struct Scheduler {
    pub state: ReminderState,
    usage: Option<UsageCache>,
}

fn kind_tag(kind: &ReminderKind) -> &'static str {
    match kind {
        ReminderKind::Sedentary { .. } => nk::KIND_SEDENTARY,
        ReminderKind::EyeCare => nk::KIND_EYE,
        ReminderKind::LateNight { .. } => nk::KIND_LATE_NIGHT,
        ReminderKind::AppLimit { .. } => nk::KIND_APP_LIMIT,
    }
}

fn still_enabled(kind: &ReminderKind, cfg: &Config) -> bool {
    let r = &cfg.reminders;
    match kind {
        ReminderKind::Sedentary { .. } => r.sedentary.enabled,
        ReminderKind::EyeCare => r.eye.enabled,
        ReminderKind::LateNight { .. } => r.late_night.enabled,
        ReminderKind::AppLimit { exe_name, .. } => {
            !cfg.record.is_excluded(exe_name)
                && r.app_limits
                    .iter()
                    .any(|l| l.enabled && l.exe_name.eq_ignore_ascii_case(exe_name))
        }
    }
}

impl Scheduler {
    pub fn load(db: &echo_core::Db) -> Scheduler {
        let state = ReminderState::load(db.conn()).unwrap_or_else(|e| {
            echo_core::log_warn!("读取提醒状态失败：{e}");
            ReminderState::default()
        });
        Scheduler { state, usage: None }
    }

    /// 配置变了：额度列表可能变了，丢掉缓存；已关闭的提醒不再从推迟队列里弹出。
    pub fn on_config(&mut self, cfg: &Config) {
        self.usage = None;
        self.state.pending.retain(|p| still_enabled(&p.kind, cfg));
    }
}

impl Daemon {
    /// 推进一次提醒状态机。
    pub fn run_reminders(&mut self, now: i64) {
        if self.maintenance.is_some() {
            return;
        }
        let paused = self.rec.is_paused();
        let active = self.rec.is_recording() && !self.rec.is_away();
        let usage = if active {
            self.limit_usage(now)
        } else {
            Vec::new()
        };
        let tick = Tick {
            now,
            active,
            away_since: self.rec.away_since(),
            dnd: if active {
                dnd::query()
            } else {
                Default::default()
            },
            app_usage_today: &usage,
        };
        let decisions = self.scheduler.state.tick(&tick, &self.config, &self.tz);
        if paused {
            self.scheduler.state.pending.clear();
        } else {
            for d in decisions {
                match d {
                    Decision::Show(kind) => self.show_reminder(&kind, now),
                    Decision::Defer(kind) => {
                        echo_core::log_info!("免打扰中，推迟提醒：{}", kind_tag(&kind));
                    }
                }
            }
        }
        if let Err(e) = self.scheduler.state.save(self.db.conn()) {
            echo_core::log_warn!("保存提醒状态失败：{e}");
        }
    }

    /// 「稍后提醒」（管道 `Snooze`）。
    pub fn snooze(&mut self, kind: SnoozeKind, minutes: u32) {
        let now = crate::win::now_unix();
        self.scheduler.state.snooze(kind, minutes, now);
        let _ = self.scheduler.state.save(self.db.conn());
        echo_core::log_info!("{} 分钟后再提醒：{}", minutes, kind.as_str());
    }

    fn show_reminder(&mut self, kind: &ReminderKind, now: i64) {
        let day = daytime::logical_day(now, self.config.day_start(), &self.tz);
        let msg = reminder_message(kind, day);
        let mut actions = Vec::new();
        match SnoozeKind::of(kind) {
            Some(k) => actions.push(Action::Protocol {
                label: "稍后提醒".into(),
                uri: EchoUri::Snooze {
                    kind: k,
                    minutes: DEFAULT_SNOOZE_MINUTES,
                }
                .to_uri(),
            }),
            None => actions.push(Action::Protocol {
                label: "看看今天".into(),
                uri: EchoUri::Open {
                    page: "screen".into(),
                }
                .to_uri(),
            }),
        }
        actions.push(Action::Dismiss {
            label: msg.button.into(),
        });
        let tag = kind_tag(kind);
        let toast = Toast {
            tag,
            title: &msg.title,
            body: &msg.body,
            illustration: msg.illustration,
            launch: EchoUri::Open {
                page: "home".into(),
            }
            .to_uri(),
            actions,
        };
        let shown = self.toaster.show(&toast);
        echo_core::log_info!("提醒 {tag}：{}", if shown { "已发送" } else { "发送失败" });
        self.log_notification(now, tag, &msg.title, &msg.body);
    }

    /// 配置了额度的应用今天（逻辑日）各用了多少秒。
    fn limit_usage(&mut self, now: i64) -> Vec<(String, i64)> {
        let names: Vec<String> = self
            .config
            .reminders
            .app_limits
            .iter()
            .filter(|l| {
                l.enabled && l.minutes_per_day > 0 && !self.config.record.is_excluded(&l.exe_name)
            })
            .map(|l| l.exe_name.trim().to_string())
            .collect();
        if names.is_empty() {
            self.scheduler.usage = None;
            return Vec::new();
        }
        let ds = self.config.day_start();
        let day = daytime::logical_day(now, ds, &self.tz);
        let range = TimeRange::from(daytime::day_range(day, ds, &self.tz));
        let fresh =
            self.scheduler.usage.as_ref().is_some_and(|c| {
                c.range == range && c.flush == self.last_flush && c.names == names
            });
        if !fresh {
            let refs: Vec<&str> = names.iter().map(String::as_str).collect();
            let rows = app_usage_by_exe(self.db.conn(), range, &refs).unwrap_or_else(|e| {
                echo_core::log_warn!("查询应用时长失败：{e}");
                Vec::new()
            });
            self.scheduler.usage = Some(UsageCache {
                range,
                flush: self.last_flush,
                names: names.clone(),
                rows,
            });
        }
        let mut out = self
            .scheduler
            .usage
            .as_ref()
            .map(|c| c.rows.clone())
            .unwrap_or_default();
        // 额度通知发出后无法撤回。只计已确认在场的部分，跳过仍可回退的空闲尾段。
        let cut = self.commit_point(now);
        for f in self.rec.live_delta(now).focus {
            let secs = range.overlap(f.start_ts, f.end_ts.min(cut));
            if secs <= 0 {
                continue;
            }
            let Some(exe) = self
                .apps
                .iter()
                .find(|(_, id)| **id == f.app_id)
                .map(|(path, _)| file_name(path).to_string())
            else {
                continue;
            };
            if !names.iter().any(|n| n.eq_ignore_ascii_case(&exe)) {
                continue;
            }
            match out.iter_mut().find(|(e, _)| e.eq_ignore_ascii_case(&exe)) {
                Some((_, s)) => *s += secs,
                None => out.push((exe, secs)),
            }
        }
        out
    }
}
