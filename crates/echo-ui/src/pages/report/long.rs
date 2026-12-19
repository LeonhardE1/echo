//! 长图报告的数据（纯数据，可单元测试）：把 [`Report`] + [`ReportExtras`] 整理成一整页。
//!
//! 版式见 `ui/components/report-long.slint`。文案和卡片一致：只陈述不评判，环比用中性的说法。

use echo_core::convert::{self, format_amount, format_count, format_duration};
use echo_core::daytime::{self, DayStart, TimeZone};
use echo_core::model::AppId;
use echo_core::report::{Report, ReportExtras, ReportKind};
use time::Date;

use super::period::ReportPeriod;
use super::view::{
    self, Bar, Card, Kind, Pose, Row, compare_text, compare_text_daily, day_label, together_line,
};

const WEEKDAY_SHORT: [&str; 7] = ["一", "二", "三", "四", "五", "六", "日"];
const WEEKDAY_LONG: [&str; 7] = ["周一", "周二", "周三", "周四", "周五", "周六", "周日"];

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Tile {
    pub icon: i32,
    pub label: String,
    pub value: String,
    pub unit: String,
    pub sub: String,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Part {
    pub label: String,
    pub hours: String,
    pub percent: String,
    pub share: f32,
    pub start: f32,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct App {
    pub app_id: AppId,
    pub rank: i32,
    pub name: String,
    pub initial: String,
    pub color_id: i32,
    pub duration: String,
    pub percent: String,
    pub share: f32,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Record {
    pub icon: i32,
    pub label: String,
    pub value: String,
    pub sub: String,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Key {
    pub key: String,
    pub count: String,
    pub share: f32,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Long {
    pub kind_title: String,
    pub period: String,
    pub together: String,
    pub total_lead: String,
    /// 总时长主角（复用卡片的 n1 u1 [n2 u2]）
    pub total: Card,
    pub compare: String,
    pub total_note: String,
    pub tiles: Vec<Tile>,
    pub daily_title: String,
    pub daily_caption: String,
    pub daily: Vec<Bar>,
    pub daily_avg: f32,
    pub daily_avg_label: String,
    pub weekday: Vec<Bar>,
    pub weekday_caption: String,
    pub hourly: Vec<Bar>,
    pub hourly_caption: String,
    pub persona: String,
    pub parts: Vec<Part>,
    pub apps_caption: String,
    pub apps: Vec<App>,
    pub records: Vec<Record>,
    pub keys: f32,
    pub keys_note: String,
    pub top_keys: Vec<Key>,
    pub shortcuts: Vec<Row>,
    pub mouse: f32,
    pub mouse_decimals: i32,
    pub mouse_unit: String,
    pub mouse_rows: Vec<Row>,
    pub summary: String,
    pub signoff: String,
    pub bobo: Pose,
    pub footer: String,
}

pub struct LongInputs<'a> {
    pub tz: &'a dyn TimeZone,
    pub report: &'a Report,
    pub extras: &'a ReportExtras,
    pub period: ReportPeriod,
    pub today: Date,
    pub since: Option<Date>,
    pub day_start: DayStart,
}

// ---------------------------------------------------------------- 格式

/// 时长 → 一位小数的小时（不到 1 小时用分钟）：`("7.5", "小时")`、`("45", "分钟")`。
pub fn hours1(secs: i64) -> (String, &'static str) {
    let secs = secs.max(0);
    if secs < 3600 {
        ((secs / 60).to_string(), "分钟")
    } else {
        (format_amount_1(secs as f64 / 3600.0), "小时")
    }
}

/// 一位小数，整数时不带「.0」。
fn format_amount_1(v: f64) -> String {
    let r = (v * 10.0).round() / 10.0;
    if (r - r.round()).abs() < 1e-9 {
        format!("{}", r.round() as i64)
    } else {
        format!("{r:.1}")
    }
}

/// 大数字压成「12.3 万」：返回 (数字, 前缀单位)。
pub fn compact_count(n: i64) -> (String, &'static str) {
    let n = n.max(0);
    if n >= 100_000_000 {
        (format_amount_1(n as f64 / 1e8), "亿")
    } else if n >= 10_000 {
        (format_amount_1(n as f64 / 1e4), "万")
    } else {
        (format_count(n), "")
    }
}

/// 有记录的日子里平均每天的屏幕时间（长图里的「日均」都按有记录的天数算，和按键、点击一致）。
fn active_avg(r: &Report) -> i64 {
    if r.active_days == 0 {
        0
    } else {
        r.total_secs / r.active_days as i64
    }
}

/// 「1.7 万次」「3,766 次」
fn count_unit(n: i64, unit: &str) -> String {
    let (v, u) = compact_count(n);
    format!("{v} {u}{unit}")
}

fn percent(share: f64) -> String {
    let p = (share * 100.0).round() as i64;
    if p == 0 && share > 0.0 {
        "<1%".into()
    } else {
        format!("{p}%")
    }
}

fn clock_text(secs_of_day: i64) -> String {
    let s = secs_of_day.rem_euclid(86_400);
    format!("{}:{:02}", s / 3600, s % 3600 / 60)
}

// ---------------------------------------------------------------- 各节

pub fn build(i: &LongInputs) -> Long {
    let r = i.report;
    let x = i.extras;
    let noun = r.kind.noun();
    let mut total = Card::new(Kind::Total, "");
    total.set_duration(r.total_secs);
    let mut l = Long {
        kind_title: i.period.title().to_string(),
        period: i.period.label(i.today),
        together: together_line(i.period, i.since),
        total_lead: format!("{noun}的屏幕时间"),
        total,
        compare: compare_text(r.kind, r.compare.current_secs, r.compare.previous_secs),
        total_note: if r.total_secs >= 3600 {
            format!(
                "够看 {} 部电影",
                format_amount(convert::movies(r.total_secs))
            )
        } else {
            String::new()
        },
        ..Default::default()
    };
    l.tiles = tiles(r, x);
    daily(&mut l, r);
    weekday(&mut l, r, i.today);
    hourly(&mut l, x, i.day_start);
    apps(&mut l, r, x);
    l.records = records(r, x, i.day_start, i.tz);
    keyboard(&mut l, r, x);
    let m = view::mouse(r);
    (l.mouse, l.mouse_decimals, l.mouse_unit) = (m.n1, m.n1_decimals, m.u1);
    l.mouse_rows = m.rows;
    l.summary.clone_from(&r.bobo_line);
    l.signoff = view::next_line(r.kind).to_string();
    l.bobo = if r.kind == ReportKind::Year {
        Pose::Celebrate
    } else {
        Pose::Glasses
    };
    l.footer = format!(
        "{} · 生成于 {} 年 {} 月 {} 日",
        i.period.title(),
        i.today.year(),
        u8::from(i.today.month()),
        i.today.day()
    );
    l
}

fn tiles(r: &Report, x: &ReportExtras) -> Vec<Tile> {
    let days = r.active_days.max(1) as i64;
    let per_day = |n: i64, unit: &str| format!("日均 {}", count_unit(n / days, unit));
    let mut out = Vec::with_capacity(6);

    let (v, u) = hours1(active_avg(r));
    out.push(Tile {
        icon: 0,
        label: "日均屏幕时间".into(),
        value: v,
        unit: u.into(),
        sub: r
            .busiest_day
            .map(|d| format!("最多的一天 {}", format_duration(d.secs)))
            .unwrap_or_default(),
    });
    out.push(Tile {
        icon: 1,
        label: "有记录的天数".into(),
        value: r.active_days.to_string(),
        unit: format!("/ {} 天", r.daily.len()),
        sub: x
            .first_use_avg
            .map(|s| format!("平均每天 {} 开始", clock_text(s)))
            .unwrap_or_default(),
    });
    let (v, u) = compact_count(r.input.keys);
    out.push(Tile {
        icon: 2,
        label: "按键".into(),
        value: v,
        unit: format!("{u}次"),
        sub: per_day(r.input.keys, "次"),
    });
    let clicks = r.input.lclick + r.input.rclick + r.input.mclick;
    let (v, u) = compact_count(clicks);
    out.push(Tile {
        icon: 3,
        label: "点击".into(),
        value: v,
        unit: format!("{u}次"),
        sub: per_day(clicks, "次"),
    });
    let (n, dec, unit) = view::distance(r.input.mouse_mm);
    out.push(Tile {
        icon: 4,
        label: "鼠标里程".into(),
        value: if dec > 0 {
            format!("{n:.1}")
        } else {
            format!("{n:.0}")
        },
        unit: unit.into(),
        sub: format!("日均 {}", convert::format_distance(r.input.mouse_mm / days)),
    });
    let (v, u) = compact_count(r.input.scroll);
    out.push(Tile {
        icon: 5,
        label: "滚轮".into(),
        value: v,
        unit: format!("{u}格"),
        sub: per_day(r.input.scroll, "格"),
    });
    out
}

fn daily(l: &mut Long, r: &Report) {
    l.daily = super::view_charts::bars(r);
    if r.kind == ReportKind::Year {
        l.daily_title = "每个月".into();
        let mut months = [0i64; 12];
        for d in &r.daily {
            months[usize::from(u8::from(d.day.month())) - 1] += d.secs.max(0);
        }
        let max = months.iter().copied().max().unwrap_or(0);
        let used: Vec<i64> = months.iter().copied().filter(|&v| v > 0).collect();
        if max > 0 && !used.is_empty() {
            let avg = used.iter().sum::<i64>() / used.len() as i64;
            l.daily_avg = avg as f32 / max as f32;
            l.daily_avg_label = format!("月均 {}", format_duration(avg));
            let top = months.iter().position(|&v| v == max).unwrap_or(0);
            l.daily_caption = format!("{} 月最忙，一共用了 {}", top + 1, format_duration(max));
        } else {
            l.daily_avg = -1.0;
        }
    } else {
        l.daily_title = "每一天".into();
        let max = r.daily.iter().map(|d| d.secs).max().unwrap_or(0);
        let avg = active_avg(r);
        if max > 0 && avg > 0 {
            l.daily_avg = (avg as f32 / max as f32).min(1.0);
            l.daily_avg_label = format!("日均 {}", format_duration(avg));
        } else {
            l.daily_avg = -1.0;
        }
        if let Some(d) = r.busiest_day {
            let more = compare_text_daily(d.secs, avg);
            l.daily_caption = format!(
                "最忙的是 {}，用了 {}{}",
                day_label(d.day),
                format_duration(d.secs),
                if more.is_empty() {
                    String::new()
                } else {
                    format!("，{more}")
                }
            );
        }
    }
}

/// 月报 / 年度：平均每个周几（从第一天有记录算到今天，认识之前的空白日子不拉低平均）。
fn weekday(l: &mut Long, r: &Report, today: Date) {
    if r.kind == ReportKind::Week {
        return;
    }
    let Some(first) = r.daily.iter().find(|d| d.secs > 0).map(|d| d.day) else {
        return;
    };
    let mut sum = [0i64; 7];
    let mut n = [0i64; 7];
    for d in r.daily.iter().filter(|d| d.day >= first && d.day <= today) {
        let w = d.day.weekday().number_days_from_monday() as usize;
        sum[w] += d.secs.max(0);
        n[w] += 1;
    }
    let avg: Vec<i64> = (0..7).map(|w| sum[w] / n[w].max(1)).collect();
    let max = avg.iter().copied().max().unwrap_or(0);
    if max <= 0 {
        return;
    }
    let top = avg.iter().position(|&v| v == max).unwrap_or(0);
    let (low, low_v) = avg
        .iter()
        .enumerate()
        .min_by_key(|&(_, &v)| v)
        .map_or((0, 0), |(w, &v)| (w, v));
    l.weekday = avg
        .iter()
        .enumerate()
        .map(|(w, &v)| Bar {
            value: v as f32 / max as f32,
            label: WEEKDAY_SHORT[w].to_string(),
            highlight: w == top,
        })
        .collect();
    l.weekday_caption = format!(
        "{}最忙，平均 {}；{}最轻松，平均 {}",
        WEEKDAY_LONG[top],
        format_duration(max),
        WEEKDAY_LONG[low],
        format_duration(low_v)
    );
}

/// 作息标签：按各时段占比给一个中性的称呼。
pub fn persona(hourly: &[i64; 24]) -> &'static str {
    let total: i64 = hourly.iter().sum();
    if total <= 0 {
        return "";
    }
    let share = |hours: std::ops::Range<usize>| {
        hours.map(|h| hourly[h % 24]).sum::<i64>() as f64 / total as f64
    };
    if share(0..5) >= 0.1 {
        "夜猫子"
    } else if share(5..9) >= 0.12 {
        "早起鸟"
    } else if share(18..24) >= 0.45 {
        "晚间型"
    } else if share(9..18) >= 0.55 {
        "白天派"
    } else {
        "全天候"
    }
}

fn hourly(l: &mut Long, x: &ReportExtras, start: DayStart) {
    let h0 = usize::from(start.hour);
    let max = x.hourly.iter().copied().max().unwrap_or(0);
    let peak = x.hourly.iter().position(|&v| v == max && v > 0);
    l.hourly = (0..24)
        .map(|k| {
            let h = (h0 + k) % 24;
            Bar {
                value: if max > 0 {
                    x.hourly[h] as f32 / max as f32
                } else {
                    0.0
                },
                label: if k % 6 == 0 {
                    format!("{h}:00")
                } else {
                    String::new()
                },
                highlight: Some(h) == peak,
            }
        })
        .collect();
    if let Some(p) = peak {
        l.hourly_caption = format!("最常在 {p}:00–{}:00 之间用电脑", (p + 1) % 24);
    }
    l.persona = persona(&x.hourly).to_string();

    let total: i64 = x.hourly.iter().sum();
    let ranges: [(&str, &str, std::ops::Range<usize>); 4] = [
        ("上午", "6–12 点", 6..12),
        ("下午", "12–18 点", 12..18),
        ("晚上", "18–24 点", 18..24),
        ("深夜", "0–6 点", 0..6),
    ];
    let mut start_share = 0.0f32;
    for (label, hours, range) in ranges {
        let secs: i64 = range.map(|h| x.hourly[h]).sum();
        let share = if total > 0 {
            secs as f64 / total as f64
        } else {
            0.0
        };
        l.parts.push(Part {
            label: label.into(),
            hours: hours.into(),
            percent: if total > 0 {
                percent(share)
            } else {
                "—".into()
            },
            share: share as f32,
            start: start_share,
        });
        start_share += share as f32;
    }
}

fn apps(l: &mut Long, r: &Report, x: &ReportExtras) {
    let top = x.ranking.first().map_or(0, |a| a.secs).max(1);
    l.apps = x
        .ranking
        .iter()
        .enumerate()
        .map(|(k, a)| App {
            app_id: a.app_id,
            rank: k as i32 + 1,
            name: a.name.clone(),
            initial: a.name.chars().next().map(String::from).unwrap_or_default(),
            color_id: crate::theme::data_color_index(a.app_id) as i32,
            duration: format_duration(a.secs),
            percent: percent(a.share),
            share: a.secs as f32 / top as f32,
        })
        .collect();
    if let Some(a) = x.ranking.first() {
        l.apps_caption = format!(
            "{}，{} 陪你最久，占了 {} 的屏幕时间",
            r.kind.noun(),
            a.name,
            percent(a.share)
        );
    }
}

fn records(r: &Report, x: &ReportExtras, start: DayStart, tz: &dyn TimeZone) -> Vec<Record> {
    let mut out = Vec::new();
    if let Some(d) = r.busiest_day {
        let more = compare_text_daily(d.secs, active_avg(r));
        out.push(Record {
            icon: 10,
            label: "最忙的一天".into(),
            value: day_label(d.day),
            sub: if more.is_empty() {
                format!("用了 {}", format_duration(d.secs))
            } else {
                format!("用了 {}，{more}", format_duration(d.secs))
            },
        });
    }
    if let Some(f) = &x.longest_focus {
        out.push(Record {
            icon: 9,
            label: "最长的一次专注".into(),
            value: format!("{} · {}", f.name, format_duration(f.secs())),
            sub: format!(
                "{} {} 开始，中间没有切换应用",
                short_day(f.start, tz),
                clock_text(daytime::local_secs_of_day(f.start, tz))
            ),
        });
    }
    if let Some(lu) = r.latest_use {
        let secs = i64::from(lu.clock.hour) * 3600 + i64::from(lu.clock.minute) * 60;
        let late = secs < start.secs();
        out.push(Record {
            icon: 8,
            label: "最晚的一次".into(),
            value: if late {
                format!("凌晨 {}", lu.clock)
            } else {
                lu.clock.to_string()
            },
            sub: if late {
                format!("{}，忙到了第二天", day_label(lu.day))
            } else {
                day_label(lu.day)
            },
        });
    }
    if let Some(s) = x.first_use_avg {
        out.push(Record {
            icon: 7,
            label: "平均每天的开始".into(),
            value: format!("{} 左右", clock_text(s)),
            sub: format!("有记录的 {} 天里第一次打开电脑的平均时刻", r.active_days),
        });
    }
    out
}

fn short_day(ts: i64, tz: &dyn TimeZone) -> String {
    let d = daytime::local_date(ts, tz);
    format!("{} 月 {} 日", u8::from(d.month()), d.day())
}

fn keyboard(l: &mut Long, r: &Report, x: &ReportExtras) {
    l.keys = r.input.keys.max(0) as f32;
    if r.input.keys > 0 {
        l.keys_note = format!(
            "够打完 {} 页《小王子》，或者写 {} 篇 800 字作文",
            format_amount(convert::book_pages(r.input.keys)),
            format_amount(convert::essays(r.input.keys))
        );
    }
    let top = x.top_keys.first().map_or(1, |k| k.2.max(1));
    l.top_keys = x
        .top_keys
        .iter()
        .map(|&(_, name, n)| {
            let (v, u) = compact_count(n);
            Key {
                key: name.to_string(),
                count: format!("{v} {u}次"),
                share: n as f32 / top as f32,
            }
        })
        .collect();
    let top = x.top_shortcuts.first().map_or(1, |s| s.1.max(1));
    l.shortcuts = x
        .top_shortcuts
        .iter()
        .map(|(combo, n)| Row {
            label: combo.clone(),
            value: format!("{} 次", format_count(*n)),
            keys: combo.split('+').map(|p| p.trim().to_string()).collect(),
            share: *n as f32 / top as f32,
            color_id: -1,
            ..Default::default()
        })
        .collect();
}
