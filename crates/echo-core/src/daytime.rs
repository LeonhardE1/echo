//! 「一天的起点」换算。
//!
//! Echo 的「一天」不是从 0:00 开始，而是从用户设定的起点（默认 4:00）开始：凌晨 1 点仍属于「昨天」。
//! 这里把 unix 秒换算成「逻辑日」（[`time::Date`]），以及求某个逻辑日的 `[start, end)` unix 秒区间。
//!
//! 时区偏移通过 [`TimeZone`] trait 由调用方提供：
//! - 测试用 [`FixedOffset`] 或闭包 `|ts| -> i32`；
//! - 实际运行用 [`SystemTz`]（`time` 的 `local-offset`，在 Windows 上是可靠的）；daemon 也可以自己用 Win32 实现这个 trait。
//!
//! 所有区间都按「当时的」本地偏移换算，所以夏令时切换那天会是 23 或 25 小时，不会错位。

use time::{Date, Duration, OffsetDateTime, UtcOffset, Weekday};

pub const SECS_PER_DAY: i64 = 86_400;
/// 1970-01-01 的儒略日。
const UNIX_EPOCH_JULIAN_DAY: i64 = 2_440_588;

/// 给定 unix 秒，返回当时本地时间相对 UTC 的偏移（秒，东为正）。
pub trait TimeZone {
    fn offset_at(&self, ts: i64) -> i32;
}

/// 固定偏移（秒），主要用于测试。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FixedOffset(pub i32);

impl TimeZone for FixedOffset {
    fn offset_at(&self, _ts: i64) -> i32 {
        self.0
    }
}

impl<F: Fn(i64) -> i32> TimeZone for F {
    fn offset_at(&self, ts: i64) -> i32 {
        self(ts)
    }
}

/// 系统本地时区。用 `time` 的 `UtcOffset::local_offset_at`（Windows 上调用 Win32，没有 Unix 上的 soundness 限制）；
/// 取不到时按 UTC 处理。
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemTz;

impl TimeZone for SystemTz {
    fn offset_at(&self, ts: i64) -> i32 {
        OffsetDateTime::from_unix_timestamp(ts)
            .ok()
            .and_then(|t| UtcOffset::local_offset_at(t).ok())
            .map_or(0, |o| o.whole_seconds())
    }
}

/// 仅覆盖日历换算的偏移。时间戳和经过时长仍使用 UTC 秒。
#[derive(Debug, Clone, Copy)]
pub struct ConfiguredTz<T = SystemTz> {
    pub system: T,
    pub fixed: Option<FixedOffset>,
}

impl<T: TimeZone> TimeZone for ConfiguredTz<T> {
    fn offset_at(&self, ts: i64) -> i32 {
        self.fixed
            .map_or_else(|| self.system.offset_at(ts), |offset| offset.0)
    }
}

/// 一天的起点（本地时间）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DayStart {
    pub hour: u8,
    pub minute: u8,
}

impl Default for DayStart {
    fn default() -> Self {
        DayStart { hour: 4, minute: 0 }
    }
}

impl DayStart {
    /// 超出范围的值会被夹到 0:00–23:59。
    pub fn new(hour: u8, minute: u8) -> Self {
        DayStart {
            hour: hour.min(23),
            minute: minute.min(59),
        }
    }

    pub fn secs(self) -> i64 {
        i64::from(self.hour.min(23)) * 3600 + i64::from(self.minute.min(59)) * 60
    }
}

fn date_from_epoch_days(days: i64) -> Date {
    let jd = (UNIX_EPOCH_JULIAN_DAY + days).clamp(
        i64::from(Date::MIN.to_julian_day()),
        i64::from(Date::MAX.to_julian_day()),
    );
    Date::from_julian_day(jd as i32).unwrap_or(Date::MIN)
}

fn epoch_days(date: Date) -> i64 {
    i64::from(date.to_julian_day()) - UNIX_EPOCH_JULIAN_DAY
}

/// unix 秒所在的逻辑日。
pub fn logical_day(ts: i64, start: DayStart, tz: &dyn TimeZone) -> Date {
    let local = ts + i64::from(tz.offset_at(ts)) - start.secs();
    date_from_epoch_days(local.div_euclid(SECS_PER_DAY))
}

/// 把「本地时间（自 1970-01-01 00:00 本地起的秒数）」换回 unix 秒。
/// 夏令时跳过的那一段本地时间会落到切换之后。
fn local_to_utc(local: i64, tz: &dyn TimeZone) -> i64 {
    let guess = local - i64::from(tz.offset_at(local));
    let utc = local - i64::from(tz.offset_at(guess));
    if utc + i64::from(tz.offset_at(utc)) == local {
        utc
    } else {
        // 本地时间不存在（被夏令时跳过），取两个候选中较晚的那个
        guess.max(utc)
    }
}

/// 逻辑日的起点（unix 秒）。
pub fn day_start_ts(date: Date, start: DayStart, tz: &dyn TimeZone) -> i64 {
    local_to_utc(epoch_days(date) * SECS_PER_DAY + start.secs(), tz)
}

/// 逻辑日的 `[start, end)` unix 秒区间。
pub fn day_range(date: Date, start: DayStart, tz: &dyn TimeZone) -> (i64, i64) {
    (
        day_start_ts(date, start, tz),
        day_start_ts(next_day(date), start, tz),
    )
}

/// 连续多个逻辑日 `[first, last]` 的整体区间。
pub fn days_range(first: Date, last: Date, start: DayStart, tz: &dyn TimeZone) -> (i64, i64) {
    (
        day_start_ts(first, start, tz),
        day_start_ts(next_day(last), start, tz),
    )
}

pub fn next_day(date: Date) -> Date {
    date.next_day().unwrap_or(date)
}

pub fn prev_day(date: Date) -> Date {
    date.previous_day().unwrap_or(date)
}

/// 所在周的周一（Echo 的一周从周一开始）。
pub fn week_monday(date: Date) -> Date {
    let back = i64::from(date.weekday().number_days_from_monday());
    date - Duration::days(back)
}

/// 所在周的 7 天（周一到周日）。
pub fn week_days(date: Date) -> [Date; 7] {
    let monday = week_monday(date);
    std::array::from_fn(|i| monday + Duration::days(i as i64))
}

/// 所在月的第一天和最后一天。
pub fn month_bounds(date: Date) -> (Date, Date) {
    let first = date.replace_day(1).unwrap_or(date);
    let last =
        Date::from_calendar_date(date.year(), date.month(), date.month().length(date.year()))
            .unwrap_or(date);
    (first, last)
}

pub fn is_weekend(date: Date) -> bool {
    matches!(date.weekday(), Weekday::Saturday | Weekday::Sunday)
}

/// `YYYY-MM-DD`，用于 `shortcut_day.day`、`ritual_log.day`。
pub fn day_key(date: Date) -> String {
    format!(
        "{:04}-{:02}-{:02}",
        date.year(),
        u8::from(date.month()),
        date.day()
    )
}

pub fn parse_day_key(s: &str) -> Option<Date> {
    let mut it = s.splitn(3, '-');
    let y: i32 = it.next()?.parse().ok()?;
    let m: u8 = it.next()?.parse().ok()?;
    let d: u8 = it.next()?.parse().ok()?;
    Date::from_calendar_date(y, time::Month::try_from(m).ok()?, d).ok()
}

/// 向下取整到分钟（`input_minute.minute_ts`）。
pub fn minute_floor(ts: i64) -> i64 {
    ts - ts.rem_euclid(60)
}

/// 向下取整到「本地整点」（`key_hour.hour_ts`）。对半小时时区也按本地整点对齐。
pub fn local_hour_floor(ts: i64, tz: &dyn TimeZone) -> i64 {
    let local = ts + i64::from(tz.offset_at(ts));
    ts - local.rem_euclid(3600)
}

/// 本地时间的小时数（0–23），用于按小时分布。
pub fn local_hour(ts: i64, tz: &dyn TimeZone) -> u8 {
    let local = ts + i64::from(tz.offset_at(ts));
    (local.rem_euclid(SECS_PER_DAY) / 3600) as u8
}

/// 本地时间是当天的第几秒（0–86399）。
pub fn local_secs_of_day(ts: i64, tz: &dyn TimeZone) -> i64 {
    (ts + i64::from(tz.offset_at(ts))).rem_euclid(SECS_PER_DAY)
}

/// 本地日历日期（不考虑一天的起点，0:00 换日）。节日判断用。
pub fn local_date(ts: i64, tz: &dyn TimeZone) -> Date {
    logical_day(ts, DayStart::new(0, 0), tz)
}

/// 距逻辑日起点过了多少秒（0–86399）：起点 4:00 时，凌晨 1:00 返回 21 小时。
pub fn secs_since_day_start(ts: i64, start: DayStart, tz: &dyn TimeZone) -> i64 {
    (local_secs_of_day(ts, tz) - start.secs()).rem_euclid(SECS_PER_DAY)
}

/// `[first, last]` 的每一天（`last < first` 时为空）。
pub fn days_between(first: Date, last: Date) -> Vec<Date> {
    let mut out = Vec::new();
    let mut d = first;
    while d <= last {
        out.push(d);
        match d.next_day() {
            Some(n) => d = n,
            None => break,
        }
    }
    out
}

/// 两个日期相差的天数（`b - a`）。
pub fn days_diff(a: Date, b: Date) -> i64 {
    epoch_days(b) - epoch_days(a)
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::{date, datetime};

    const CST: FixedOffset = FixedOffset(8 * 3600);

    #[test]
    fn local_helpers() {
        let t = ts(datetime!(2026-12-11 01:30), 8 * 3600);
        assert_eq!(local_secs_of_day(t, &CST), 5400);
        assert_eq!(local_date(t, &CST), date!(2026 - 12 - 11));
        assert_eq!(
            secs_since_day_start(t, DayStart::default(), &CST),
            21 * 3600 + 1800
        );
        let days = days_between(date!(2026 - 12 - 30), date!(2027 - 01 - 02));
        assert_eq!(days.len(), 4);
        assert!(days_between(date!(2026 - 12 - 30), date!(2026 - 12 - 01)).is_empty());
        assert_eq!(days_diff(date!(2026 - 12 - 30), date!(2027 - 01 - 02)), 3);
    }

    fn ts(dt: time::PrimitiveDateTime, offset_secs: i32) -> i64 {
        dt.assume_offset(UtcOffset::from_whole_seconds(offset_secs).unwrap())
            .unix_timestamp()
    }

    #[test]
    fn before_start_belongs_to_previous_day() {
        let s = DayStart::default();
        // 2026-12-11 01:30 本地 → 仍属于 12-10
        let t = ts(datetime!(2026-12-11 01:30), 8 * 3600);
        assert_eq!(logical_day(t, s, &CST), date!(2026 - 12 - 10));
        // 03:59:59 仍是昨天，04:00 是今天
        let t = ts(datetime!(2026-12-11 03:59:59), 8 * 3600);
        assert_eq!(logical_day(t, s, &CST), date!(2026 - 12 - 10));
        let t = ts(datetime!(2026-12-11 04:00), 8 * 3600);
        assert_eq!(logical_day(t, s, &CST), date!(2026 - 12 - 11));
    }

    #[test]
    fn crossing_midnight_same_logical_day() {
        let s = DayStart::default();
        let a = ts(datetime!(2026-12-10 23:59:59), 8 * 3600);
        let b = ts(datetime!(2026-12-11 00:00:00), 8 * 3600);
        assert_eq!(logical_day(a, s, &CST), logical_day(b, s, &CST));
    }

    #[test]
    fn midnight_start_is_calendar_day() {
        let s = DayStart::new(0, 0);
        let a = ts(datetime!(2026-12-10 23:59:59), 8 * 3600);
        let b = ts(datetime!(2026-12-11 00:00:00), 8 * 3600);
        assert_eq!(logical_day(a, s, &CST), date!(2026 - 12 - 10));
        assert_eq!(logical_day(b, s, &CST), date!(2026 - 12 - 11));
    }

    #[test]
    fn day_range_is_start_to_next_start() {
        let s = DayStart::new(4, 30);
        let (a, b) = day_range(date!(2026 - 12 - 11), s, &CST);
        assert_eq!(a, ts(datetime!(2026-12-11 04:30), 8 * 3600));
        assert_eq!(b, ts(datetime!(2026-12-12 04:30), 8 * 3600));
        assert_eq!(logical_day(a, s, &CST), date!(2026 - 12 - 11));
        assert_eq!(logical_day(b - 1, s, &CST), date!(2026 - 12 - 11));
        assert_eq!(logical_day(b, s, &CST), date!(2026 - 12 - 12));
    }

    #[test]
    fn negative_offsets_and_pre_epoch() {
        let ny = FixedOffset(-5 * 3600);
        let s = DayStart::default();
        let t = ts(datetime!(2026-01-01 02:00), -5 * 3600);
        assert_eq!(logical_day(t, s, &ny), date!(2025 - 12 - 31));
        let (a, _) = day_range(date!(1969 - 12 - 31), s, &ny);
        assert_eq!(a, ts(datetime!(1969-12-31 04:00), -5 * 3600));
        assert_eq!(logical_day(a, s, &ny), date!(1969 - 12 - 31));
    }

    /// 模拟欧洲中部时间：2026-03-29 01:00 UTC 起 +2，2026-10-25 01:00 UTC 起回到 +1。
    fn cet(ts: i64) -> i32 {
        let spring = datetime!(2026-03-29 01:00 UTC).unix_timestamp();
        let autumn = datetime!(2026-10-25 01:00 UTC).unix_timestamp();
        if (spring..autumn).contains(&ts) {
            7200
        } else {
            3600
        }
    }

    #[test]
    fn dst_days_are_23_and_25_hours_and_start_stays_local() {
        let s = DayStart::default();
        let (a, b) = day_range(date!(2026 - 03 - 28), s, &cet);
        assert_eq!(b - a, 23 * 3600);
        assert_eq!(a, ts(datetime!(2026-03-28 04:00), 3600));
        assert_eq!(b, ts(datetime!(2026-03-29 04:00), 7200));

        let (a, b) = day_range(date!(2026 - 10 - 24), s, &cet);
        assert_eq!(b - a, 25 * 3600);
        assert_eq!(b, ts(datetime!(2026-10-25 04:00), 3600));

        // 夏令时期间，本地 03:59 仍属于前一天，04:00 属于当天
        let t = ts(datetime!(2026-07-01 03:59), 7200);
        assert_eq!(logical_day(t, s, &cet), date!(2026 - 06 - 30));
        assert_eq!(logical_day(t + 60, s, &cet), date!(2026 - 07 - 01));

        // 切换发生在凌晨 2–3 点，落在起点之前：切换前后都属于同一逻辑日
        let before = datetime!(2026-03-29 00:59 UTC).unix_timestamp();
        let after = datetime!(2026-03-29 01:01 UTC).unix_timestamp();
        assert_eq!(logical_day(before, s, &cet), date!(2026 - 03 - 28));
        assert_eq!(logical_day(after, s, &cet), date!(2026 - 03 - 28));
    }

    #[test]
    fn day_start_inside_dst_gap_moves_after_gap() {
        // 起点 2:30 正好落在 3-29 被跳过的 02:00–03:00 里
        let s = DayStart::new(2, 30);
        let a = day_start_ts(date!(2026 - 03 - 29), s, &cet);
        assert_eq!(a, datetime!(2026-03-29 01:00 UTC).unix_timestamp() + 1800);
        let (x, y) = day_range(date!(2026 - 03 - 28), s, &cet);
        assert!(y > x);
    }

    #[test]
    fn consecutive_days_tile_without_gaps() {
        let s = DayStart::default();
        let mut d = date!(2026 - 01 - 01);
        for _ in 0..366 {
            let (_, end) = day_range(d, s, &cet);
            let (next_start, _) = day_range(next_day(d), s, &cet);
            assert_eq!(end, next_start);
            d = next_day(d);
        }
    }

    #[test]
    fn week_and_month_helpers() {
        // 2026-12-11 是周五
        let days = week_days(date!(2026 - 12 - 11));
        assert_eq!(days[0], date!(2026 - 12 - 07));
        assert_eq!(days[6], date!(2026 - 12 - 13));
        assert_eq!(week_monday(date!(2026 - 12 - 07)), date!(2026 - 12 - 07));
        assert_eq!(
            month_bounds(date!(2028 - 02 - 10)),
            (date!(2028 - 02 - 01), date!(2028 - 02 - 29))
        );
        assert!(is_weekend(date!(2026 - 12 - 12)));
    }

    #[test]
    fn day_key_roundtrip() {
        let d = date!(2026 - 03 - 05);
        assert_eq!(day_key(d), "2026-03-05");
        assert_eq!(parse_day_key("2026-03-05"), Some(d));
        assert_eq!(parse_day_key("2026-13-05"), None);
        assert_eq!(parse_day_key("abc"), None);
    }

    #[test]
    fn hour_and_minute_floors() {
        let india = FixedOffset(5 * 3600 + 1800);
        let t = ts(datetime!(2026-12-11 10:47:13), 5 * 3600 + 1800);
        assert_eq!(
            local_hour_floor(t, &india),
            ts(datetime!(2026-12-11 10:00), 5 * 3600 + 1800)
        );
        assert_eq!(local_hour(t, &india), 10);
        assert_eq!(
            minute_floor(t),
            ts(datetime!(2026-12-11 10:47), 5 * 3600 + 1800)
        );
        assert_eq!(minute_floor(-1), -60);
    }

    #[test]
    fn system_tz_gives_sane_offset() {
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let off = SystemTz.offset_at(now);
        assert!((-14 * 3600..=14 * 3600).contains(&off));
        let d = logical_day(now, DayStart::default(), &SystemTz);
        let (a, b) = day_range(d, DayStart::default(), &SystemTz);
        assert!(a <= now && now < b);
    }
}
