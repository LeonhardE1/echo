//! daemon ↔ UI 的命名管道协议（只有协议和编解码，管道读写在 daemon / UI 里用 Win32 实现）。
//!
//! - 管道名：[`pipe_name_for_current_user`]，形如 `\\.\pipe\Echo.<用户名>`，避免多用户冲突。
//! - 帧格式：一行一个 JSON（UTF-8，`\n` 结尾），见 [`encode_line`] / [`decode_line`]。
//! - 一问一答：客户端写一行 [`Request`]，服务端回一行 [`Response`]。
//!
//! 例：
//! ```text
//! → {"cmd":"GetLiveDelta"}
//! ← {"type":"LiveDelta","now":1765400000,"paused":false,"focus":[...],...}
//! → {"cmd":"Pause","duration":{"minutes":30}}
//! ← {"type":"Ok"}
//! ```

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::model::{
    AppId, DaySummary, FocusSpan, InputCounts, InputMinute, KeyHourCount, ShortcutCount, TimeRange,
};
use crate::reminder::SnoozeKind;
use crate::stats;

pub mod uri;

/// 协议版本，改了不兼容的字段就 +1。
pub const PROTOCOL_VERSION: u32 = 1;

/// 单行最大长度，读端超过就断开，防止异常数据撑爆内存。
pub const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;

/// 在维护期间保留单实例句柄，即使 daemon 意外退出也不允许新实例进入数据库。
pub const DAEMON_MUTEX: &str = r"Local\Echo.Daemon";
/// 由 UI 操作线程持有。线程或进程退出时 Windows 自动放弃所有权。
pub const MAINTENANCE_MUTEX: &str = r"Local\Echo.Maintenance";

const PIPE_PREFIX: &str = r"\\.\pipe\Echo.";

/// 指定用户的管道名。用户名里管道名不允许的字符（`\`）和非 ASCII 可见字符替换成 `_`。
pub fn pipe_name(user: &str) -> String {
    let user: String = user
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() && c != '\\' && c != '/' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let user = if user.is_empty() {
        "default".to_string()
    } else {
        user
    };
    format!("{PIPE_PREFIX}{user}")
}

/// 当前用户的管道名（读取 `USERDOMAIN` + `USERNAME` 环境变量）。
/// 设了 `ECHO_DATA_DIR` 时带上 [`crate::paths::instance_suffix`]，独立数据目录不会连到正式的 daemon。
pub fn pipe_name_for_current_user() -> String {
    let user = std::env::var("USERNAME").unwrap_or_default();
    let name = match std::env::var("USERDOMAIN") {
        Ok(domain) if !domain.is_empty() => pipe_name(&format!("{domain}.{user}")),
        _ => pipe_name(&user),
    };
    name + &crate::paths::instance_suffix()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PauseFor {
    /// 暂停若干分钟
    Minutes(u32),
    /// 暂停到下一个逻辑日的起点
    UntilTomorrow,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd")]
pub enum Request {
    /// 取 daemon 内存里还没落盘的数据
    GetLiveDelta,
    /// 重新读取 config.toml
    ReloadConfig,
    /// 暂停记录
    Pause {
        duration: PauseFor,
    },
    /// 恢复记录
    Resume,
    /// 落盘并退出（卸载程序也用它）
    Quit,
    Status,
    /// 「稍后提醒」：`minutes` 分钟后再提醒一次（Toast 按钮 `echo://snooze/<kind>` 经 Echo.exe 转发）
    Snooze {
        kind: SnoozeKind,
        minutes: u32,
    },
    /// UI 执行完 `export::delete_all_data` 后发送：daemon 清空内存里的 app_id 缓存和未落盘数据
    DataReset,
    /// 临时停止采集并确认落盘，不覆盖用户暂停截止时间。
    BeginMaintenance,
    /// UI 释放维护锁后刷新缓存，恢复先前的采集状态。可重试。
    EndMaintenance,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub version: String,
    pub protocol: u32,
    pub pid: u32,
    pub started_at: i64,
    pub now: i64,
    /// 暂停到什么时候（unix 秒），`None` 表示正在记录
    pub paused_until: Option<i64>,
    pub last_flush: Option<i64>,
}

/// daemon 内存中尚未落盘的数据。
///
/// 约定：
/// - `focus` 里包括当前进行中的区间（结束时间填 `now`）；
/// - 所有 app_id 都已经由 daemon 写入 `app` 表（见 [`crate::Db::ensure_app`]）；
/// - 被排除的应用不出现在这里；
/// - 只有计数，没有按键内容和顺序。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LiveDelta {
    pub now: i64,
    pub paused: bool,
    /// 当前前台应用（离开或暂停时为 `None`）
    pub current_app: Option<AppId>,
    pub focus: Vec<FocusSpan>,
    pub input: Vec<InputMinute>,
    pub key_hours: Vec<KeyHourCount>,
    pub shortcuts: Vec<ShortcutCount>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Response {
    Ok,
    LiveDelta(LiveDelta),
    Status(DaemonStatus),
    Error { message: String },
}

impl LiveDelta {
    /// 区间内未落盘的前台秒数。
    pub fn focus_secs_in(&self, range: TimeRange) -> i64 {
        self.focus
            .iter()
            .map(|f| range.overlap(f.start_ts, f.end_ts))
            .sum()
    }

    /// 区间内未落盘的键鼠计数。
    pub fn input_in(&self, range: TimeRange) -> InputCounts {
        let mut c = InputCounts::default();
        for m in self.input.iter().filter(|m| range.contains(m.minute_ts)) {
            c.add(&m.counts);
        }
        c
    }

    /// 把未落盘的数据合并进从数据库查出的 [`DaySummary`]（时长、时间色带、应用排行、键鼠合计、本周各天）。
    pub fn merge_into(&self, summary: &mut DaySummary) {
        let range = summary.range;
        let clipped: Vec<FocusSpan> = self
            .focus
            .iter()
            .filter_map(|f| {
                range.clip(f.start_ts, f.end_ts).map(|(s, e)| FocusSpan {
                    app_id: f.app_id,
                    start_ts: s,
                    end_ts: e,
                })
            })
            .collect();

        summary.screen_secs += clipped.iter().map(|f| f.end_ts - f.start_ts).sum::<i64>();

        if !clipped.is_empty() {
            let mut spans: Vec<FocusSpan> = summary
                .timeline
                .iter()
                .map(|t| FocusSpan {
                    app_id: t.app_id,
                    start_ts: t.start,
                    end_ts: t.end,
                })
                .collect();
            spans.extend_from_slice(&clipped);
            summary.timeline = stats::build_timeline(&spans, stats::TIMELINE_MERGE_GAP_SECS);

            for f in &clipped {
                let secs = f.end_ts - f.start_ts;
                match summary.apps.iter_mut().find(|a| a.app_id == f.app_id) {
                    Some(a) => a.secs += secs,
                    None => summary.apps.push(crate::model::AppUsage {
                        app_id: f.app_id,
                        secs,
                    }),
                }
            }
            stats::sort_usage(&mut summary.apps);
        }

        summary.input.add(&self.input_in(range));

        for day in &mut summary.week {
            day.secs += self.focus_secs_in(day.range);
        }
    }
}

/// 序列化成一行（带 `\n`）。
pub fn encode_line<T: Serialize>(msg: &T) -> String {
    let mut s = serde_json::to_string(msg).unwrap_or_else(|e| {
        // 这些结构都能序列化，走到这里说明有 bug；回一个错误响应而不是 panic
        serde_json::to_string(&Response::Error {
            message: e.to_string(),
        })
        .unwrap_or_default()
    });
    s.push('\n');
    s
}

/// 解析一行（允许末尾带 `\r\n` / `\n`）。
pub fn decode_line<T: DeserializeOwned>(line: &str) -> Result<T, serde_json::Error> {
    serde_json::from_str(line.trim_end_matches(['\r', '\n']))
}

impl Request {
    pub fn to_line(&self) -> String {
        encode_line(self)
    }

    pub fn from_line(line: &str) -> Result<Self, serde_json::Error> {
        decode_line(line)
    }
}

impl Response {
    pub fn to_line(&self) -> String {
        encode_line(self)
    }

    pub fn from_line(line: &str) -> Result<Self, serde_json::Error> {
        decode_line(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{AppUsage, DayTotal, TimelineSegment};
    use time::macros::date;

    #[test]
    fn pipe_name_is_per_user_and_sanitized() {
        assert_eq!(pipe_name("alice"), r"\\.\pipe\Echo.alice");
        assert_eq!(
            pipe_name(r"CORP\bob smith"),
            r"\\.\pipe\Echo.CORP_bob_smith"
        );
        assert_eq!(pipe_name("张三"), r"\\.\pipe\Echo.__");
        assert_eq!(pipe_name(""), r"\\.\pipe\Echo.default");
        assert!(pipe_name_for_current_user().starts_with(r"\\.\pipe\Echo."));
    }

    #[test]
    fn request_wire_format() {
        assert_eq!(
            Request::GetLiveDelta.to_line(),
            "{\"cmd\":\"GetLiveDelta\"}\n"
        );
        assert_eq!(
            Request::Pause {
                duration: PauseFor::Minutes(30)
            }
            .to_line(),
            "{\"cmd\":\"Pause\",\"duration\":{\"minutes\":30}}\n"
        );
        assert_eq!(
            Request::Pause {
                duration: PauseFor::UntilTomorrow
            }
            .to_line(),
            "{\"cmd\":\"Pause\",\"duration\":\"until_tomorrow\"}\n"
        );
    }

    #[test]
    fn new_request_wire_format() {
        assert_eq!(
            Request::Snooze {
                kind: SnoozeKind::LateNight,
                minutes: 15
            }
            .to_line(),
            "{\"cmd\":\"Snooze\",\"kind\":\"late_night\",\"minutes\":15}\n"
        );
        assert_eq!(Request::DataReset.to_line(), "{\"cmd\":\"DataReset\"}\n");
    }

    #[test]
    fn requests_roundtrip() {
        for req in [
            Request::GetLiveDelta,
            Request::ReloadConfig,
            Request::Pause {
                duration: PauseFor::Minutes(15),
            },
            Request::Pause {
                duration: PauseFor::UntilTomorrow,
            },
            Request::Resume,
            Request::Quit,
            Request::Status,
            Request::Snooze {
                kind: SnoozeKind::Sedentary,
                minutes: 10,
            },
            Request::DataReset,
            Request::BeginMaintenance,
            Request::EndMaintenance,
        ] {
            assert_eq!(Request::from_line(&req.to_line()).unwrap(), req);
        }
        assert_eq!(
            Request::from_line("{\"cmd\":\"Quit\"}\r\n").unwrap(),
            Request::Quit
        );
        assert!(Request::from_line("{\"cmd\":\"Nope\"}").is_err());
        assert!(Request::from_line("garbage").is_err());
    }

    #[test]
    fn responses_roundtrip() {
        let delta = LiveDelta {
            now: 1000,
            paused: false,
            current_app: Some(1),
            focus: vec![FocusSpan {
                app_id: 1,
                start_ts: 900,
                end_ts: 1000,
            }],
            input: vec![InputMinute {
                minute_ts: 960,
                app_id: 1,
                counts: InputCounts {
                    keys: 3,
                    mouse_mm: 40,
                    ..Default::default()
                },
            }],
            key_hours: vec![KeyHourCount {
                hour_ts: 0,
                vk: 0x41,
                count: 3,
            }],
            shortcuts: vec![ShortcutCount {
                day: "2026-12-11".into(),
                combo: "Ctrl+S".into(),
                count: 1,
            }],
        };
        for resp in [
            Response::Ok,
            Response::LiveDelta(delta),
            Response::Status(DaemonStatus {
                version: "0.1.0".into(),
                protocol: PROTOCOL_VERSION,
                pid: 42,
                started_at: 1,
                now: 2,
                paused_until: None,
                last_flush: Some(2),
            }),
            Response::Error {
                message: "坏了".into(),
            },
        ] {
            let line = resp.to_line();
            assert!(line.ends_with('\n') && !line[..line.len() - 1].contains('\n'));
            assert_eq!(Response::from_line(&line).unwrap(), resp);
        }
        // 缺字段的 LiveDelta 用默认值
        let r = Response::from_line("{\"type\":\"LiveDelta\",\"now\":5}").unwrap();
        assert_eq!(
            r,
            Response::LiveDelta(LiveDelta {
                now: 5,
                ..Default::default()
            })
        );
    }

    #[test]
    fn merge_live_delta_into_summary() {
        let range = TimeRange::new(1000, 2000);
        let mut s = DaySummary {
            day: date!(2026 - 12 - 11),
            range,
            screen_secs: 300,
            timeline: vec![
                TimelineSegment {
                    app_id: 1,
                    start: 1000,
                    end: 1100,
                },
                TimelineSegment {
                    app_id: 2,
                    start: 1100,
                    end: 1300,
                },
            ],
            apps: vec![
                AppUsage {
                    app_id: 2,
                    secs: 200,
                },
                AppUsage {
                    app_id: 1,
                    secs: 100,
                },
            ],
            input: InputCounts {
                keys: 10,
                ..Default::default()
            },
            week: vec![
                DayTotal {
                    day: date!(2026 - 12 - 10),
                    range: TimeRange::new(0, 1000),
                    secs: 50,
                },
                DayTotal {
                    day: date!(2026 - 12 - 11),
                    range,
                    secs: 300,
                },
            ],
        };
        let delta = LiveDelta {
            now: 1600,
            current_app: Some(1),
            focus: vec![
                // 接着已落盘的 app 2，应在色带上合并
                FocusSpan {
                    app_id: 2,
                    start_ts: 1300,
                    end_ts: 1400,
                },
                // 新应用 3
                FocusSpan {
                    app_id: 3,
                    start_ts: 1400,
                    end_ts: 1450,
                },
                // 进行中的 app 1
                FocusSpan {
                    app_id: 1,
                    start_ts: 1450,
                    end_ts: 1600,
                },
            ],
            input: vec![
                InputMinute {
                    minute_ts: 1440,
                    app_id: 3,
                    counts: InputCounts {
                        keys: 5,
                        lclick: 1,
                        ..Default::default()
                    },
                },
                InputMinute {
                    minute_ts: 2040,
                    app_id: 3,
                    counts: InputCounts {
                        keys: 100,
                        ..Default::default()
                    },
                },
            ],
            ..Default::default()
        };
        delta.merge_into(&mut s);
        assert_eq!(s.screen_secs, 600);
        assert_eq!(
            s.timeline,
            vec![
                TimelineSegment {
                    app_id: 1,
                    start: 1000,
                    end: 1100
                },
                TimelineSegment {
                    app_id: 2,
                    start: 1100,
                    end: 1400
                },
                TimelineSegment {
                    app_id: 3,
                    start: 1400,
                    end: 1450
                },
                TimelineSegment {
                    app_id: 1,
                    start: 1450,
                    end: 1600
                },
            ]
        );
        assert_eq!(
            s.apps,
            vec![
                AppUsage {
                    app_id: 2,
                    secs: 300
                },
                AppUsage {
                    app_id: 1,
                    secs: 250
                },
                AppUsage {
                    app_id: 3,
                    secs: 50
                },
            ]
        );
        assert_eq!((s.input.keys, s.input.lclick), (15, 1));
        assert_eq!(s.week[0].secs, 50);
        assert_eq!(s.week[1].secs, 600);
    }
}
