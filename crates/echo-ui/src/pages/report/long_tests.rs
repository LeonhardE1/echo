use echo_core::daytime::DayStart;
use echo_core::report::{LongestFocus, RankedApp, ReportExtras, ReportKind};
use time::macros::date;

use super::long::{self, LongInputs, compact_count, hours1, persona};
use super::period::ReportPeriod;
use super::view_tests::week_report;

fn extras() -> ReportExtras {
    let mut hourly = [0i64; 24];
    hourly[9] = 3600;
    hourly[14] = 7200;
    hourly[21] = 10_800;
    hourly[1] = 1800;
    ReportExtras {
        hourly,
        ranking: vec![
            RankedApp {
                app_id: 3,
                name: "Code".into(),
                secs: 20_000,
                share: 0.5,
            },
            RankedApp {
                app_id: 9,
                name: "Edge".into(),
                secs: 10_000,
                share: 0.25,
            },
        ],
        longest_focus: Some(LongestFocus {
            app_id: 3,
            name: "Code".into(),
            start: 1_764_550_800,
            end: 1_764_550_800 + 2 * 3600 + 15 * 60,
        }),
        top_keys: vec![(0x20, "空格", 12_000), (0x45, "E", 3000)],
        top_shortcuts: vec![("Ctrl+C".into(), 40), ("Ctrl+Shift+T".into(), 10)],
        first_use_avg: Some(9 * 3600 + 8 * 60),
    }
}

#[test]
fn number_formats() {
    assert_eq!(hours1(45 * 60), ("45".to_string(), "分钟"));
    assert_eq!(hours1(7 * 3600 + 1800), ("7.5".to_string(), "小时"));
    assert_eq!(hours1(3 * 3600), ("3".to_string(), "小时"));
    assert_eq!(compact_count(9_999), ("9,999".to_string(), ""));
    assert_eq!(compact_count(123_456), ("12.3".to_string(), "万"));
    assert_eq!(compact_count(250_000_000), ("2.5".to_string(), "亿"));
}

#[test]
fn persona_by_hours() {
    let mut h = [0i64; 24];
    assert_eq!(persona(&h), "");
    h[10] = 100;
    h[15] = 100;
    assert_eq!(persona(&h), "白天派");
    h[2] = 40;
    assert_eq!(persona(&h), "夜猫子");
    h[2] = 0;
    h[20] = 300;
    assert_eq!(persona(&h), "晚间型");
}

#[test]
fn week_long_report() {
    let r = week_report();
    let x = extras();
    let l = long::build(&LongInputs {
        tz: &echo_core::daytime::FixedOffset(0),
        report: &r,
        extras: &x,
        period: ReportPeriod::Week(date!(2026 - 11 - 30)),
        today: date!(2026 - 12 - 12),
        since: Some(date!(2026 - 06 - 01)),
        day_start: DayStart::default(),
    });
    assert_eq!(l.kind_title, "周报");
    assert!(l.together.starts_with("这是我们一起的第"));
    assert_eq!(l.total_lead, "这一周的屏幕时间");
    assert!(l.compare.starts_with("比上周多"));
    assert_eq!(l.tiles.len(), 6);
    assert_eq!(l.tiles[1].value, "5");
    assert_eq!(l.tiles[1].unit, "/ 7 天");
    assert_eq!(l.tiles[1].sub, "平均每天 9:08 开始");
    // 周报：每天 7 根柱子，没有「平均每个周几」
    assert_eq!(l.daily.len(), 7);
    assert!(l.weekday.is_empty());
    assert!(l.daily_avg > 0.0 && l.daily_avg <= 1.0);
    assert!(l.daily_caption.starts_with("最忙的是 12 月 2 日 · 周三"));
    // 24 小时从一天起点（4:00）排起，峰值是 21 点
    assert_eq!(l.hourly.len(), 24);
    assert_eq!(l.hourly[0].label, "4:00");
    assert!(l.hourly[17].highlight);
    assert_eq!(l.hourly_caption, "最常在 21:00–22:00 之间用电脑");
    assert_eq!(l.persona, "晚间型");
    let total: f32 = l.parts.iter().map(|p| p.share).sum();
    assert!((total - 1.0).abs() < 1e-4);
    assert_eq!(
        l.parts[3].start,
        l.parts[0].share + l.parts[1].share + l.parts[2].share
    );
    // 应用排行
    assert_eq!(l.apps.len(), 2);
    assert_eq!((l.apps[0].rank, l.apps[0].share), (1, 1.0));
    assert_eq!(l.apps[1].share, 0.5);
    assert_eq!(l.apps[0].percent, "50%");
    assert!(l.apps_caption.contains("Code"));
    // 高光：最忙的一天、最长专注、最晚、平均开始
    assert_eq!(l.records.len(), 4);
    assert_eq!(l.records[1].value, "Code · 2 小时 15 分");
    // 键盘
    assert_eq!(l.top_keys[0].count, "1.2 万次");
    assert_eq!(l.tiles[2].sub, "日均 2,469 次");
    assert_eq!(l.top_keys[1].share, 0.25);
    assert_eq!(l.shortcuts[1].keys, vec!["Ctrl", "Shift", "T"]);
    assert_eq!(l.signoff, "下周见");
    assert!(l.footer.contains("生成于 2026 年 12 月 12 日"));
}

#[test]
fn month_long_report_has_weekday_pattern() {
    let mut r = week_report();
    r.kind = ReportKind::Month;
    let l = long::build(&LongInputs {
        tz: &echo_core::daytime::FixedOffset(0),
        report: &r,
        extras: &ReportExtras::default(),
        period: ReportPeriod::Month(2026, time::Month::December),
        today: date!(2026 - 12 - 12),
        since: None,
        day_start: DayStart::default(),
    });
    assert_eq!(l.weekday.len(), 7);
    // 周三（30000 秒）最忙
    assert!(l.weekday[2].highlight);
    assert!(l.weekday_caption.starts_with("周三最忙"));
    assert!(l.apps.is_empty());
    assert!(l.hourly_caption.is_empty());
    assert_eq!(l.parts[0].percent, "—");
}
