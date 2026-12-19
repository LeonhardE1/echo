//! 用户设置：`<data_dir>\config.toml`。
//!
//! - 缺少的字段一律用默认值，未知字段忽略（老版本 / 新版本的配置文件都能读）；
//! - 枚举值写错（例如 `accent = "purple"`）时回落到默认值，不会让整个文件失效；
//! - 写入用「临时文件 + 改名」，避免写一半断电。
//!
//! 修改后 UI 通过 [`crate::ipc::Request::ReloadConfig`] 通知 daemon 重新读取。

use std::fmt;
use std::io;
use std::path::Path;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::daytime::{ConfiguredTz, DayStart, FixedOffset, SystemTz};

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub appearance: Appearance,
    pub record: Record,
    pub reminders: Reminders,
    pub rituals: Rituals,
    pub dnd: Dnd,
    pub update: Update,
}

// ---------------------------------------------------------------- 更新

/// 检查更新（唯一的联网功能，可以关闭）：只请求 GitHub Releases，不上传任何数据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Update {
    /// 每天在后台检查一次新版本
    pub auto_check: bool,
    /// 发现新版本后，在没有打开主窗口时静默下载并安装
    pub auto_install: bool,
}

impl Default for Update {
    fn default() -> Self {
        Update {
            auto_check: true,
            auto_install: true,
        }
    }
}

// ---------------------------------------------------------------- 外观

/// 强调色预设（DESIGN.md 1.2）。波波的颜色固定，不受它影响。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AccentPreset {
    /// 杏橘（默认）
    #[default]
    Apricot,
    /// 薄荷
    Mint,
    /// 晴空
    Sky,
    /// 莓果
    Berry,
    /// 琥珀
    Amber,
    /// 石墨
    Graphite,
}

impl AccentPreset {
    pub const ALL: [AccentPreset; 6] = [
        AccentPreset::Apricot,
        AccentPreset::Mint,
        AccentPreset::Sky,
        AccentPreset::Berry,
        AccentPreset::Amber,
        AccentPreset::Graphite,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            AccentPreset::Apricot => "apricot",
            AccentPreset::Mint => "mint",
            AccentPreset::Sky => "sky",
            AccentPreset::Berry => "berry",
            AccentPreset::Amber => "amber",
            AccentPreset::Graphite => "graphite",
        }
    }

    /// 未知名字返回 `None`。
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|p| p.as_str().eq_ignore_ascii_case(s.trim()))
    }

    /// 在 Theme 里的序号（0–5）。
    pub fn index(self) -> usize {
        Self::ALL.iter().position(|p| *p == self).unwrap_or(0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ThemeMode {
    Light,
    Dark,
    #[default]
    System,
}

impl ThemeMode {
    pub const ALL: [ThemeMode; 3] = [ThemeMode::Light, ThemeMode::Dark, ThemeMode::System];

    pub fn as_str(self) -> &'static str {
        match self {
            ThemeMode::Light => "light",
            ThemeMode::Dark => "dark",
            ThemeMode::System => "system",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|p| p.as_str().eq_ignore_ascii_case(s.trim()))
    }
}

/// 写成字符串、读的时候认不出就用默认值的枚举。
macro_rules! lenient_str_enum {
    ($t:ty) => {
        impl Serialize for $t {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_str(self.as_str())
            }
        }
        impl<'de> Deserialize<'de> for $t {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let s = String::deserialize(d)?;
                Ok(<$t>::parse(&s).unwrap_or_default())
            }
        }
    };
}
lenient_str_enum!(AccentPreset);
lenient_str_enum!(ThemeMode);

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Appearance {
    pub accent: AccentPreset,
    pub theme: ThemeMode,
}

// ---------------------------------------------------------------- 记录

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Record {
    /// 一天的起点（本地时间），默认 4:00
    pub day_start_hour: u8,
    pub day_start_minute: u8,
    /// 固定 UTC 偏移（分钟，东为正），省略时跟随系统。
    pub utc_offset_minutes: Option<i32>,
    /// 多少分钟无输入算离开
    pub idle_minutes: u32,
    /// 不记录的应用（exe 名，大小写不敏感，例如 `KeePass.exe`）
    pub excluded_apps: Vec<String>,
    /// 两份名单独立保存。白名单为空时不记录任何应用。
    pub allowlist_enabled: bool,
    pub allowed_apps: Vec<String>,
}

impl Default for Record {
    fn default() -> Self {
        Record {
            day_start_hour: 4,
            day_start_minute: 0,
            idle_minutes: 5,
            utc_offset_minutes: None,
            excluded_apps: Vec::new(),
            allowlist_enabled: false,
            allowed_apps: Vec::new(),
        }
    }
}

impl Record {
    pub fn day_start(&self) -> DayStart {
        DayStart::new(self.day_start_hour, self.day_start_minute)
    }

    /// 离开判定阈值（秒），至少 1 分钟。
    pub fn idle_secs(&self) -> u32 {
        self.idle_minutes.max(1) * 60
    }

    pub fn time_zone(&self) -> ConfiguredTz {
        let fixed = self
            .utc_offset_minutes
            .filter(|m| (-720..=840).contains(m))
            .map(|m| FixedOffset(m * 60));
        ConfiguredTz {
            system: SystemTz,
            fixed,
        }
    }

    pub fn app_list(&self) -> &[String] {
        if self.allowlist_enabled {
            &self.allowed_apps
        } else {
            &self.excluded_apps
        }
    }

    pub fn app_list_mut(&mut self) -> &mut Vec<String> {
        if self.allowlist_enabled {
            &mut self.allowed_apps
        } else {
            &mut self.excluded_apps
        }
    }

    pub fn same_app_filter(&self, other: &Self) -> bool {
        self.allowlist_enabled == other.allowlist_enabled && self.app_list() == other.app_list()
    }

    pub fn is_excluded(&self, exe_name: &str) -> bool {
        self.is_listed(exe_name) != self.allowlist_enabled
    }

    pub fn is_listed(&self, exe_name: &str) -> bool {
        self.app_list()
            .iter()
            .any(|e| e.trim().eq_ignore_ascii_case(exe_name.trim()))
    }
}

// ---------------------------------------------------------------- 提醒

/// 本地时刻 `HH:MM`，在 TOML 里写成字符串。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ClockTime {
    pub hour: u8,
    pub minute: u8,
}

impl ClockTime {
    pub const fn new(hour: u8, minute: u8) -> Self {
        ClockTime { hour, minute }
    }

    pub fn parse(s: &str) -> Option<Self> {
        let (h, m) = s.trim().split_once(':')?;
        let (hour, minute): (u8, u8) = (h.parse().ok()?, m.parse().ok()?);
        (hour < 24 && minute < 60).then_some(ClockTime { hour, minute })
    }

    pub fn minutes_of_day(self) -> u32 {
        u32::from(self.hour) * 60 + u32::from(self.minute)
    }
}

impl fmt::Display for ClockTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02}:{:02}", self.hour, self.minute)
    }
}

impl Serialize for ClockTime {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ClockTime {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        ClockTime::parse(&s).ok_or_else(|| serde::de::Error::custom(format!("无效的时间 {s:?}")))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Reminders {
    pub sedentary: Sedentary,
    pub eye: EyeCare,
    pub late_night: LateNight,
    /// 应用额度
    pub app_limits: Vec<AppLimit>,
}

/// 久坐：连续活跃 `minutes` 分钟，中间没有 ≥ `break_minutes` 的离开。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Sedentary {
    pub enabled: bool,
    pub minutes: u32,
    pub break_minutes: u32,
}

impl Default for Sedentary {
    fn default() -> Self {
        Sedentary {
            enabled: true,
            minutes: 50,
            break_minutes: 5,
        }
    }
}

/// 护眼 20-20-20（默认关闭）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EyeCare {
    pub enabled: bool,
    pub interval_minutes: u32,
    /// 每次看远处多少秒（文案里用）
    pub look_away_secs: u32,
}

impl Default for EyeCare {
    fn default() -> Self {
        EyeCare {
            enabled: false,
            interval_minutes: 20,
            look_away_secs: 20,
        }
    }
}

/// 深夜：过了 `after`（本地时间）仍在使用。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LateNight {
    pub enabled: bool,
    pub after: ClockTime,
}

impl Default for LateNight {
    fn default() -> Self {
        LateNight {
            enabled: true,
            after: ClockTime::new(0, 30),
        }
    }
}

/// 应用每日额度，到 80% 和 100% 各提醒一次。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppLimit {
    /// exe 名（大小写不敏感）
    pub exe_name: String,
    pub minutes_per_day: u32,
    pub enabled: bool,
}

impl Default for AppLimit {
    fn default() -> Self {
        AppLimit {
            exe_name: String::new(),
            minutes_per_day: 60,
            enabled: true,
        }
    }
}

// ---------------------------------------------------------------- 仪式

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Rituals {
    /// 早安卡片
    pub morning: bool,
    /// 收工卡片
    pub wrap_up: bool,
    /// 收工时间：过了这个时间后第一次锁屏触发
    pub wrap_up_after: ClockTime,
    /// 周一早安附带周报入口
    pub weekly_report: bool,
    /// 里程碑卡片
    pub milestones: bool,
    /// 节日彩蛋
    pub holidays: bool,
    /// 生日（`MM-DD`），用于节日彩蛋；不填就不触发
    pub birthday: Option<String>,
    /// 前一天没有触发收工卡片时，在早安卡片里补上昨日回顾
    pub recap_missed_wrap_up: bool,
}

impl Default for Rituals {
    fn default() -> Self {
        Rituals {
            morning: true,
            wrap_up: true,
            wrap_up_after: ClockTime::new(18, 0),
            weekly_report: true,
            milestones: true,
            holidays: true,
            birthday: None,
            recap_missed_wrap_up: true,
        }
    }
}

// ---------------------------------------------------------------- 免打扰

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Dnd {
    /// 全屏 / 演示 / 游戏时推迟提醒
    pub when_fullscreen: bool,
    /// 遵从系统「专注」模式
    pub follow_focus_assist: bool,
    /// 固定的安静时段
    pub quiet_hours: bool,
    pub quiet_start: ClockTime,
    pub quiet_end: ClockTime,
    /// 推迟的提醒最多等多少分钟，过期就不再弹（避免看完一部电影后弹出两小时前的久坐提醒）
    pub max_defer_minutes: u32,
}

impl Dnd {
    /// 本地时刻（当天第几分钟）是否在安静时段内（支持跨午夜，例如 22:00–8:00）。
    pub fn in_quiet_hours(&self, minute_of_day: u32) -> bool {
        if !self.quiet_hours {
            return false;
        }
        let (a, b) = (
            self.quiet_start.minutes_of_day(),
            self.quiet_end.minutes_of_day(),
        );
        if a <= b {
            (a..b).contains(&minute_of_day)
        } else {
            minute_of_day >= a || minute_of_day < b
        }
    }
}

impl Default for Dnd {
    fn default() -> Self {
        Dnd {
            when_fullscreen: true,
            follow_focus_assist: true,
            quiet_hours: false,
            quiet_start: ClockTime::new(22, 0),
            quiet_end: ClockTime::new(8, 0),
            max_defer_minutes: 30,
        }
    }
}

// ---------------------------------------------------------------- 读写

impl Config {
    pub fn day_start(&self) -> DayStart {
        self.record.day_start()
    }

    pub fn from_toml(s: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(s)
    }

    pub fn to_toml(&self) -> String {
        toml::to_string_pretty(self).unwrap_or_default()
    }

    /// 读取配置。文件不存在返回默认值；格式错误返回 `InvalidData`（调用方一般记日志后用默认值）。
    pub fn load(path: &Path) -> io::Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(s) => Self::from_toml(&s).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e),
        }
    }

    /// 读取配置，任何错误都回落到默认值并写日志。
    pub fn load_or_default(path: &Path) -> Self {
        Self::load(path).unwrap_or_else(|e| {
            crate::log_warn!("读取配置失败，使用默认值：{e}");
            Config::default()
        })
    }

    /// 原子写入（临时文件 + 改名）。
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, self.to_toml())?;
        std::fs::rename(&tmp, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults() {
        let c = Config::default();
        assert_eq!(c.appearance.accent, AccentPreset::Apricot);
        assert_eq!(c.appearance.theme, ThemeMode::System);
        assert_eq!(c.day_start(), DayStart::new(4, 0));
        assert_eq!(c.record.idle_minutes, 5);
        assert_eq!(c.record.idle_secs(), 300);
        assert!(c.record.excluded_apps.is_empty());
        assert!(!c.record.allowlist_enabled);
        assert_eq!(c.record.time_zone().fixed, None);
        assert!(c.reminders.sedentary.enabled);
        assert_eq!(c.reminders.sedentary.minutes, 50);
        assert!(!c.reminders.eye.enabled);
        assert_eq!(c.reminders.eye.interval_minutes, 20);
        assert_eq!(c.reminders.late_night.after, ClockTime::new(0, 30));
        assert!(c.reminders.app_limits.is_empty());
        assert!(c.rituals.morning && c.rituals.wrap_up);
        assert!(c.dnd.when_fullscreen);
        assert_eq!(c.dnd.max_defer_minutes, 30);
        assert!(c.rituals.recap_missed_wrap_up);
        assert_eq!(c.reminders.eye.look_away_secs, 20);
    }

    #[test]
    fn quiet_hours_wrap_midnight() {
        let mut d = Dnd::default();
        assert!(!d.in_quiet_hours(23 * 60));
        d.quiet_hours = true;
        assert!(d.in_quiet_hours(23 * 60));
        assert!(d.in_quiet_hours(7 * 60 + 59));
        assert!(!d.in_quiet_hours(8 * 60));
        assert!(!d.in_quiet_hours(12 * 60));
        d.quiet_start = ClockTime::new(12, 0);
        d.quiet_end = ClockTime::new(13, 0);
        assert!(d.in_quiet_hours(12 * 60 + 30));
        assert!(!d.in_quiet_hours(23 * 60));
    }

    #[test]
    fn empty_file_is_default() {
        assert_eq!(Config::from_toml("").unwrap(), Config::default());
    }

    #[test]
    fn missing_fields_use_defaults_and_unknown_are_ignored() {
        let c = Config::from_toml(
            r#"
            future_key = 1
            [appearance]
            accent = "mint"
            shiny = true
            [record]
            day_start_hour = 5
            excluded_apps = ["KeePass.exe"]
            [reminders.late_night]
            after = "01:15"
            [[reminders.app_limits]]
            exe_name = "Game.exe"
            [unknown_section]
            x = "y"
            "#,
        )
        .unwrap();
        assert_eq!(c.appearance.accent, AccentPreset::Mint);
        assert_eq!(c.appearance.theme, ThemeMode::System);
        assert_eq!(c.day_start(), DayStart::new(5, 0));
        assert_eq!(c.record.idle_minutes, 5);
        assert!(c.record.is_excluded("keepass.EXE"));
        assert!(!c.record.is_excluded("code.exe"));
        assert!(c.reminders.late_night.enabled);
        assert_eq!(c.reminders.late_night.after, ClockTime::new(1, 15));
        assert_eq!(c.reminders.app_limits[0].minutes_per_day, 60);
        assert_eq!(c.reminders.sedentary, Sedentary::default());
    }

    #[test]
    fn unknown_enum_values_fall_back() {
        let c = Config::from_toml("[appearance]\naccent = \"purple\"\ntheme = \"DARK\"").unwrap();
        assert_eq!(c.appearance.accent, AccentPreset::Apricot);
        assert_eq!(c.appearance.theme, ThemeMode::Dark);
    }

    #[test]
    fn invalid_values_are_errors() {
        assert!(Config::from_toml("[reminders.late_night]\nafter = \"25:00\"").is_err());
        assert!(Config::from_toml("[record]\nidle_minutes = \"five\"").is_err());
    }

    #[test]
    fn toml_roundtrip_and_file_io() {
        let mut c = Config::default();
        c.appearance.accent = AccentPreset::Graphite;
        c.appearance.theme = ThemeMode::Dark;
        c.record.day_start_minute = 30;
        c.record.utc_offset_minutes = Some(345);
        c.record.allowlist_enabled = true;
        c.record.allowed_apps.push("Code.exe".into());
        c.record.excluded_apps = vec!["a.exe".into()];
        c.reminders.app_limits.push(AppLimit {
            exe_name: "b.exe".into(),
            minutes_per_day: 90,
            enabled: false,
        });
        c.rituals.birthday = Some("10-24".into());
        let text = c.to_toml();
        assert!(text.contains("accent = \"graphite\""));
        assert!(text.contains("after = \"00:30\""));
        assert_eq!(Config::from_toml(&text).unwrap(), c);

        let dir = std::env::temp_dir().join(format!("echo-config-test-{}", std::process::id()));
        let path = dir.join("config.toml");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(Config::load(&path).unwrap(), Config::default());
        c.save(&path).unwrap();
        assert_eq!(Config::load(&path).unwrap(), c);
        std::fs::write(&path, "not = [valid").unwrap();
        assert_eq!(
            Config::load(&path).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(Config::load_or_default(&path), Config::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn accent_index_matches_design_order() {
        assert_eq!(AccentPreset::Apricot.index(), 0);
        assert_eq!(AccentPreset::Graphite.index(), 5);
        assert_eq!(AccentPreset::parse(" Sky "), Some(AccentPreset::Sky));
    }
}
