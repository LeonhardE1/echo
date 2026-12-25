//! 数据合并导入：把 `echo-export.json` 里的记录并入当前数据库，保留已有数据。
//!
//! 合并口径（面向换机、数据丢失后回填，重复导入同一文件应保持幂等）：
//! - 应用按路径匹配，保留本机图标，应用本机过滤规则。
//! - 时间段保留本机历史，优先导入前台和活跃记录，最后回填离开时间。
//! - `input_minute` / `key_hour` / `shortcut_day` 按主键逐列取较大值：重复导入幂等，
//!   也能补回丢失或残缺的计数（跨设备同一分钟的计数不会相加）；
//! - `achievement` 取较大进度和最早解锁时间，`ritual_log` 按主键去重；
//! - `sys_event` / `notification_log` 按完整行去重；
//! - `meta` 不合并：当前安装的版本、安装日期、欢迎标记和暂停状态都保持原样。

use crate::config::Record;
use crate::notifications::KEEP_ROWS;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::error::Error as StdError;
use std::fmt;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use rusqlite::{Connection, Transaction, TransactionBehavior, params};

use crate::db::DbError;
use crate::model::AppId;

#[derive(Debug)]
pub enum ImportError {
    Json(serde_json::Error),
    Io(io::Error),
    Db(DbError),
    /// 文件结构或字段不符合 Echo 导出格式
    Format(String),
}

impl fmt::Display for ImportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ImportError::Json(e) => write!(
                f,
                "Echo JSON 结构或字段无效（第 {} 行，第 {} 列）",
                e.line(),
                e.column()
            ),
            ImportError::Io(e) => write!(f, "读取文件或备份数据库失败：{e}"),
            ImportError::Db(e) => write!(f, "{e}"),
            ImportError::Format(msg) => write!(f, "{msg}"),
        }
    }
}

impl StdError for ImportError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            ImportError::Json(e) => Some(e),
            ImportError::Io(e) => Some(e),
            ImportError::Db(e) => Some(e),
            ImportError::Format(_) => None,
        }
    }
}

impl From<serde_json::Error> for ImportError {
    fn from(e: serde_json::Error) -> Self {
        ImportError::Json(e)
    }
}

impl From<DbError> for ImportError {
    fn from(e: DbError) -> Self {
        ImportError::Db(e)
    }
}

impl From<rusqlite::Error> for ImportError {
    fn from(e: rusqlite::Error) -> Self {
        ImportError::Db(DbError::Sqlite(e))
    }
}

/// 合并导入的结果计数，用来在界面上给用户一个交代。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ImportSummary {
    pub added: usize,
    pub merged: usize,
    pub skipped: usize,
    pub backup_path: PathBuf,
    pub apps_added: usize,
    /// 命中了本机已有应用（按 exe_path 匹配）的条数
    pub apps_matched: usize,
    pub focus_spans: usize,
    pub presence_spans: usize,
    pub input_minutes: usize,
    pub key_hours: usize,
    pub shortcuts: usize,
    pub sys_events: usize,
    pub achievements: usize,
    pub rituals: usize,
    pub notifications: usize,
}

impl From<io::Error> for ImportError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

const LIMIT: u64 = 64 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Export {
    app: String,
    exported_at: i64,
    tables: Tables,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Tables {
    app: Vec<AppRow>,
    focus_span: Vec<FocusRow>,
    presence_span: Vec<PresenceRow>,
    input_minute: Vec<InputRow>,
    key_hour: Vec<KeyHourRow>,
    shortcut_day: Vec<ShortcutRow>,
    sys_event: Vec<SysEventRow>,
    achievement: Vec<AchievementRow>,
    ritual_log: Vec<RitualRow>,
    notification_log: Vec<NotificationRow>,
    meta: Vec<MetaRow>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MetaRow {
    key: String,
    value: String,
}

pub struct PreparedImport(Tables);
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AppRow {
    id: i64,
    exe_path: String,
    exe_name: String,
    display_name: Option<String>,
    first_seen: i64,
    excluded: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FocusRow {
    app_id: i64,
    #[serde(rename = "start_ts")]
    start: i64,
    #[serde(rename = "end_ts")]
    end: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PresenceRow {
    #[serde(rename = "start_ts")]
    start: i64,
    #[serde(rename = "end_ts")]
    end: i64,
    state: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InputRow {
    #[serde(rename = "minute_ts")]
    minute: i64,
    app_id: i64,
    keys: i64,
    lclick: i64,
    rclick: i64,
    mclick: i64,
    scroll: i64,
    mouse_mm: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyHourRow {
    #[serde(rename = "hour_ts")]
    hour: i64,
    vk: i64,
    count: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShortcutRow {
    day: String,
    combo: String,
    count: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AchievementRow {
    id: String,
    progress: Option<i64>,
    unlocked_at: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SysEventRow {
    ts: i64,
    kind: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NotificationRow {
    ts: i64,
    kind: String,
    title: String,
    body: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RitualRow {
    day: String,
    kind: String,
}

fn check(valid: bool, msg: &str) -> Result<(), ImportError> {
    if valid {
        Ok(())
    } else {
        Err(ImportError::Format(msg.into()))
    }
}

/// 暂停后台之前读完并验证，不再重新打开用户选择的路径。
pub fn read_export(path: &Path) -> Result<PreparedImport, ImportError> {
    let file = std::fs::File::open(path)?;
    let meta = file.metadata()?;
    check(
        meta.is_file() && meta.len() <= LIMIT,
        "请选择不超过 64 MiB 的 Echo 导出文件",
    )?;
    let mut reader = io::BufReader::new(file.take(LIMIT + 1));
    let export: Export = serde_json::from_reader(&mut reader)?;
    check(reader.get_ref().limit() > 0, "文件超出 64 MiB 限制")?;
    export.validate()
}

fn path_key(path: &str) -> String {
    // Windows 路径采用逐字符大写，不把 ß 一类字符展开成多个字符。
    path.replace('/', "\\")
        .chars()
        .map(|c| {
            let mut upper = c.to_uppercase();
            let first = upper.next().unwrap_or(c);
            if upper.next().is_none() { first } else { c }
        })
        .collect()
}

impl AppRow {
    fn filename(&self) -> &str {
        self.exe_path.rsplit(['\\', '/']).next().unwrap_or_default()
    }

    fn valid_name(&self) -> bool {
        // Windows 的应用执行别名（例如 wt.exe）可以和实际进程名不同。
        let filename = self.filename();
        let path = path_key(&self.exe_path);
        path_key(filename) == path_key(&self.exe_name)
            || (path
                .rsplit_once('\\')
                .is_some_and(|(dir, _)| dir.ends_with(r"\WINDOWSAPPS"))
                && path.ends_with(".EXE")
                && self.exe_name.to_ascii_lowercase().ends_with(".exe")
                && !self.exe_name.contains(['\\', '/', ':']))
    }
}

impl Export {
    fn validate(self) -> Result<PreparedImport, ImportError> {
        let t = self.tables;
        let now = time::OffsetDateTime::now_utc();
        let tomorrow = now.date().next_day().unwrap_or(time::Date::MAX);
        let ts = |v: i64| (0..=now.unix_timestamp()).contains(&v);
        let count = |n: i64| (0..=i64::from(i32::MAX)).contains(&n);
        let text = |s: &str| s.len() <= 4096 && !s.contains('\0');
        let label = |s: &str| text(s) && !s.trim().is_empty() && !s.chars().any(char::is_control);
        let day = |s: &str| {
            s.len() == 10
                && crate::daytime::parse_day_key(s).is_some_and(|d| {
                    d.year() >= 1970 && d <= tomorrow && crate::daytime::day_key(d) == s
                })
        };
        check(
            self.app == "Echo" && ts(self.exported_at),
            "文件来源或导出时间无效",
        )?;
        let mut versions = t.meta.iter().filter(|r| r.key == "schema_version");
        check(
            versions.next().and_then(|r| r.value.parse::<i64>().ok())
                == Some(crate::db::SCHEMA_VERSION)
                && versions.next().is_none(),
            "缺少数据库版本或版本不兼容",
        )?;
        let mut ids = HashSet::new();
        for r in &t.app {
            check(
                r.id > 0
                    && ids.insert(r.id)
                    && ts(r.first_seen)
                    && matches!(r.excluded, 0 | 1)
                    && r.exe_path.len() <= 131072
                    && !r.exe_path.chars().any(char::is_control)
                    && label(&r.exe_name)
                    && r.valid_name()
                    && r.display_name.as_deref().is_none_or(text),
                "应用编号、路径或名称无效",
            )?;
        }
        check(
            t.focus_span
                .iter()
                .all(|r| ids.contains(&r.app_id) && ts(r.start) && ts(r.end) && r.end > r.start),
            "前台区间或应用引用无效",
        )?;
        check(
            t.presence_span
                .iter()
                .all(|r| matches!(r.state, 0 | 1) && ts(r.start) && ts(r.end) && r.end > r.start),
            "在场状态或时间无效",
        )?;
        check(
            t.input_minute.iter().all(|r| {
                ids.contains(&r.app_id)
                    && ts(r.minute)
                    && r.minute % 60 == 0
                    && [r.keys, r.lclick, r.rclick, r.mclick, r.scroll, r.mouse_mm]
                        .into_iter()
                        .all(count)
            }),
            "分钟输入时间、应用引用或计数无效",
        )?;
        check(
            t.key_hour.iter().all(|r| {
                ts(r.hour) && r.hour % 60 == 0 && (1..=254).contains(&r.vk) && count(r.count)
            }),
            "按键时间、键码或计数无效",
        )?;
        check(
            t.shortcut_day
                .iter()
                .all(|r| day(&r.day) && label(&r.combo) && r.combo.len() <= 128 && count(r.count)),
            "快捷键记录无效",
        )?;
        check(
            t.sys_event
                .iter()
                .all(|r| ts(r.ts) && crate::model::SysEventKind::from_i64(r.kind).is_some()),
            "系统事件无效",
        )?;
        check(
            t.achievement.iter().all(|r| {
                label(&r.id) && r.progress.is_none_or(count) && r.unlocked_at.is_none_or(ts)
            }),
            "成就记录无效",
        )?;
        check(
            t.ritual_log.iter().all(|r| day(&r.day) && label(&r.kind)),
            "仪式记录无效",
        )?;
        check(
            t.notification_log.len() <= KEEP_ROWS as usize
                && t.notification_log
                    .iter()
                    .all(|r| ts(r.ts) && label(&r.kind) && text(&r.title) && text(&r.body)),
            "通知记录无效",
        )?;
        Ok(PreparedImport(t))
    }
}

fn data_version(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("PRAGMA data_version", [], |r| r.get(0))
}

impl PreparedImport {
    /// 调用方持有后台维护锁。备份包含 WAL 中已提交的数据，不覆盖旧备份。
    pub fn apply(
        self,
        conn: &Connection,
        record: &Record,
        backup_dir: &Path,
    ) -> Result<ImportSummary, ImportError> {
        std::fs::create_dir_all(backup_dir)?;
        let path = backup_dir.join(format!(
            "echo-before-import-{}.db",
            time::OffsetDateTime::now_utc().unix_timestamp_nanos()
        ));
        let version = data_version(conn)?;
        let dest = path
            .to_str()
            .ok_or_else(|| ImportError::Format("备份目录无效".into()))?;
        drop(std::fs::File::create_new(&path)?);
        if let Err(e) = conn.execute("VACUUM INTO ?1", [dest]) {
            let _ = std::fs::remove_file(&path);
            return Err(e.into());
        }
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)?
            .sync_all()?;
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        check(
            version == data_version(&tx)?,
            "备份期间数据库已变化，请重试",
        )?;
        let mut summary = self.merge(&tx, record)?;
        tx.commit()?;
        summary.backup_path = path;
        Ok(summary)
    }

    fn merge(self, tx: &Transaction, record: &Record) -> Result<ImportSummary, ImportError> {
        let t = self.0;
        let mut s = ImportSummary::default();
        let map = merge_apps(tx, &t.app, record, &mut s)?;
        merge_spans(tx, &map, &t.focus_span, &t.presence_span, &mut s)?;
        s.input_minutes = s.track(tx, "input_minute", t.input_minute.len(), || {
            merge_input(tx, &map, &t.input_minute)
        })?;
        s.key_hours = s.track(tx, "key_hour", t.key_hour.len(), || {
            merge_key_hours(tx, &t.key_hour)
        })?;
        s.shortcuts = s.track(tx, "shortcut_day", t.shortcut_day.len(), || {
            merge_shortcuts(tx, &t.shortcut_day)
        })?;
        s.sys_events = s.track(tx, "sys_event", t.sys_event.len(), || {
            merge_sys_events(tx, &t.sys_event)
        })?;
        s.achievements = s.track(tx, "achievement", t.achievement.len(), || {
            merge_achievements(tx, &t.achievement)
        })?;
        s.rituals = s.track(tx, "ritual_log", t.ritual_log.len(), || {
            merge_rituals(tx, &t.ritual_log)
        })?;

        s.notifications = merge_notifications(tx, &t.notification_log)?;
        s.added += s.notifications;
        s.skipped += t.notification_log.len() - s.notifications;
        if s.input_minutes + s.focus_spans + s.sys_events > 0 {
            // 下一次评估从头统计。保留本机待庆祝队列、安装日期及其他 meta。
            tx.execute(
                "DELETE FROM meta WHERE key=?1",
                [crate::achievements::META_STATE],
            )?;
        }
        Ok(s)
    }
}

impl ImportSummary {
    // 仅用于不删行的 UPSERT。WHERE 跳过未变化行，行数差就是新增数。
    fn track(
        &mut self,
        tx: &Transaction,
        table: &str,
        n: usize,
        merge: impl FnOnce() -> Result<(), ImportError>,
    ) -> Result<usize, ImportError> {
        if n == 0 {
            return Ok(0);
        }
        let size = || {
            tx.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| {
                r.get::<_, i64>(0)
            })
        };
        let before = size()?;
        let changes = tx.total_changes();
        merge()?;
        let changed = (tx.total_changes() - changes) as usize;
        let added = (size()? - before) as usize;
        check(added <= changed && changed <= n, "导入计数异常")?;
        self.added += added;
        self.merged += changed - added;
        self.skipped += n - changed;
        Ok(changed)
    }
}

fn merge_apps(
    tx: &Transaction,
    rows: &[AppRow],
    record: &Record,
    s: &mut ImportSummary,
) -> Result<HashMap<i64, AppId>, ImportError> {
    let mut map = HashMap::new();
    let mut existing = HashMap::new();
    let mut apps = tx.prepare("SELECT id,exe_path FROM app ORDER BY id")?;
    for row in apps.query_map([], |r| Ok((r.get::<_, AppId>(0)?, r.get::<_, String>(1)?)))? {
        let (id, path) = row?;
        existing.entry(path_key(&path)).or_insert(id);
    }
    for row in rows {
        let key = path_key(&row.exe_path);
        // 别名和进程名都要满足本机规则。
        let excluded = record.is_excluded(&row.exe_name) || record.is_excluded(row.filename());
        let id = if let Some(&id) = existing.get(&key) {
            s.apps_matched += 1;
            let updated=tx.execute(
                "UPDATE app SET display_name=COALESCE(display_name, ?2),
                    first_seen=MIN(first_seen,?3), excluded=MAX(excluded,?4)
                 WHERE id=?1 AND ((display_name IS NULL AND ?2 IS NOT NULL) OR first_seen>?3 OR excluded<?4)",
                params![id,row.display_name,row.first_seen,excluded])?;
            s.merged += updated;
            s.skipped += 1 - updated;
            id
        } else {
            tx.execute(
                "INSERT INTO app(exe_path, exe_name, display_name, icon, excluded, first_seen)
                     VALUES (?1, ?2, ?3, NULL, ?5, ?4)",
                params![
                    row.exe_path,
                    row.exe_name,
                    row.display_name,
                    row.first_seen,
                    excluded
                ],
            )?;
            s.apps_added += 1;
            s.added += 1;
            let id = tx.last_insert_rowid();
            existing.insert(key, id);
            id
        };
        map.insert(row.id, id);
    }
    Ok(map)
}

// 互不重叠的半开区间。写入后合并相邻段，后续查询可以整段跳过已占用时间。
#[derive(Default)]
struct Occupied(BTreeMap<i64, i64>);

impl Occupied {
    fn cover(&mut self, mut start: i64, mut end: i64) {
        if let Some((&a, &b)) = self.0.range(..=start).next_back()
            && b >= start
        {
            start = a;
            end = end.max(b);
        }
        while let Some((&a, &b)) = self.0.range(start..=end).next() {
            self.0.remove(&a);
            end = end.max(b);
        }
        self.0.insert(start, end);
    }

    fn gaps(&self, mut start: i64, end: i64) -> Vec<(i64, i64)> {
        let mut out = Vec::new();
        if let Some((_, &b)) = self.0.range(..=start).next_back() {
            start = start.max(b);
        }
        if start >= end {
            return out;
        }
        for (&a, &b) in self.0.range(start..end) {
            if start < a {
                out.push((start, a))
            }
            start = b;
        }
        if start < end {
            out.push((start, end))
        }
        out
    }
}

fn merge_spans(
    tx: &Transaction,
    map: &HashMap<i64, AppId>,
    focus: &[FocusRow],
    presence: &[PresenceRow],
    s: &mut ImportSummary,
) -> Result<(), ImportError> {
    if focus.is_empty() && presence.is_empty() {
        return Ok(());
    }
    // 前台可与活跃共存。离开不能与其中任意一类重叠。
    let mut busy = Occupied::default();
    let mut states = Occupied::default();
    let mut all = Occupied::default();
    let mut query=tx.prepare("SELECT start_ts,end_ts,2 FROM focus_span UNION ALL SELECT start_ts,end_ts,state FROM presence_span")?;
    let mut local = query.query([])?;
    while let Some(row) = local.next()? {
        let (a, b, state) = (row.get(0)?, row.get(1)?, row.get::<_, i64>(2)?);
        if state != 1 {
            busy.cover(a, b);
        }
        if state != 2 {
            states.cover(a, b);
        }
        all.cover(a, b);
    }
    let mut ins = tx.prepare("INSERT INTO focus_span(app_id,start_ts,end_ts) VALUES (?1,?2,?3)")?;
    for row in focus {
        let gaps = busy.gaps(row.start, row.end);
        s.focus_spans += usize::from(!gaps.is_empty());
        for (a, b) in gaps {
            ins.execute(params![map[&row.app_id], a, b])?;
            busy.cover(a, b);
            all.cover(a, b);
        }
    }
    let mut ins =
        tx.prepare("INSERT INTO presence_span(start_ts,end_ts,state) VALUES (?1,?2,?3)")?;
    for state in [1, 0] {
        for row in presence.iter().filter(|r| r.state == state) {
            let occupied = if state == 1 { &states } else { &all };
            let gaps = occupied.gaps(row.start, row.end);
            s.presence_spans += usize::from(!gaps.is_empty());
            for (a, b) in gaps {
                ins.execute(params![a, b, state])?;
                states.cover(a, b);
                all.cover(a, b);
            }
        }
    }
    s.added += s.focus_spans + s.presence_spans;
    s.skipped += focus.len() + presence.len() - s.focus_spans - s.presence_spans;
    Ok(())
}

fn merge_input(
    tx: &Transaction,
    map: &HashMap<i64, AppId>,
    rows: &[InputRow],
) -> Result<(), ImportError> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO input_minute(minute_ts, app_id, keys, lclick, rclick, mclick, scroll, mouse_mm)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(minute_ts, app_id) DO UPDATE SET
           keys = MAX(keys, excluded.keys),
           lclick = MAX(lclick, excluded.lclick),
           rclick = MAX(rclick, excluded.rclick),
           mclick = MAX(mclick, excluded.mclick),
           scroll = MAX(scroll, excluded.scroll),
           mouse_mm = MAX(mouse_mm, excluded.mouse_mm)
         WHERE keys<excluded.keys OR lclick<excluded.lclick OR rclick<excluded.rclick OR
               mclick<excluded.mclick OR scroll<excluded.scroll OR mouse_mm<excluded.mouse_mm",
    )?;
    for row in rows {
        let app = map[&row.app_id];
        stmt.execute(params![
            row.minute,
            app,
            row.keys,
            row.lclick,
            row.rclick,
            row.mclick,
            row.scroll,
            row.mouse_mm,
        ])?;
    }
    Ok(())
}

fn merge_key_hours(tx: &Transaction, rows: &[KeyHourRow]) -> Result<(), ImportError> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO key_hour(hour_ts, vk, count) VALUES (?1, ?2, ?3)
         ON CONFLICT(hour_ts, vk) DO UPDATE SET count = MAX(count, excluded.count) WHERE count<excluded.count",
    )?;
    for row in rows {
        stmt.execute(params![row.hour, row.vk, row.count])?;
    }
    Ok(())
}

fn merge_shortcuts(tx: &Transaction, rows: &[ShortcutRow]) -> Result<(), ImportError> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO shortcut_day(day, combo, count) VALUES (?1, ?2, ?3)
         ON CONFLICT(day, combo) DO UPDATE SET count = MAX(count, excluded.count) WHERE count<excluded.count",
    )?;
    for row in rows {
        stmt.execute(params![row.day, row.combo, row.count])?;
    }
    Ok(())
}

fn merge_sys_events(tx: &Transaction, rows: &[SysEventRow]) -> Result<(), ImportError> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO sys_event(ts, kind)
         SELECT ?1, ?2 WHERE NOT EXISTS (SELECT 1 FROM sys_event WHERE ts = ?1 AND kind = ?2)",
    )?;
    for row in rows {
        stmt.execute(params![row.ts, row.kind])?;
    }
    Ok(())
}

fn merge_achievements(tx: &Transaction, rows: &[AchievementRow]) -> Result<(), ImportError> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO achievement(id, progress, unlocked_at) VALUES (?1, ?2, ?3)
         ON CONFLICT(id) DO UPDATE SET
           progress = CASE WHEN progress IS NULL THEN excluded.progress
                           WHEN excluded.progress IS NULL THEN progress
                           ELSE MAX(progress, excluded.progress) END,
           unlocked_at = CASE WHEN unlocked_at IS NULL THEN excluded.unlocked_at
                              WHEN excluded.unlocked_at IS NULL THEN unlocked_at
                              ELSE MIN(unlocked_at, excluded.unlocked_at) END
         WHERE (excluded.progress IS NOT NULL AND (progress IS NULL OR excluded.progress>progress))
            OR (excluded.unlocked_at IS NOT NULL AND (unlocked_at IS NULL OR excluded.unlocked_at<unlocked_at))",
    )?;
    for row in rows {
        stmt.execute(params![row.id, row.progress, row.unlocked_at])?;
    }
    Ok(())
}

fn merge_rituals(tx: &Transaction, rows: &[RitualRow]) -> Result<(), ImportError> {
    let mut stmt =
        tx.prepare_cached("INSERT OR IGNORE INTO ritual_log(day, kind) VALUES (?1, ?2)")?;
    for row in rows {
        stmt.execute(params![row.day, row.kind])?;
    }
    Ok(())
}

fn merge_notifications(tx: &Transaction, rows: &[NotificationRow]) -> Result<usize, ImportError> {
    if rows.is_empty() {
        return Ok(0);
    }
    let last: i64 = tx.query_row(
        "SELECT COALESCE(MAX(rowid),0) FROM notification_log",
        [],
        |r| r.get(0),
    )?;
    let mut stmt = tx.prepare_cached(
        "INSERT INTO notification_log(ts, kind, title, body)
         SELECT ?1, ?2, ?3, ?4
         WHERE NOT EXISTS (
           SELECT 1 FROM notification_log
           WHERE ts = ?1 AND kind = ?2 AND title = ?3 AND body = ?4
         )",
    )?;
    for row in rows {
        stmt.execute(params![row.ts, row.kind, row.title, row.body])?;
    }
    // 截止秒有多条记录时优先保留本机行，防止同一文件反复导入时轮换最后几条。
    tx.execute(
        "DELETE FROM notification_log WHERE rowid NOT IN
           (SELECT rowid FROM notification_log
            ORDER BY ts DESC, (rowid <= ?2) DESC, rowid DESC LIMIT ?1)",
        params![KEEP_ROWS, last],
    )?;
    Ok(tx.query_row(
        "SELECT COUNT(*) FROM notification_log WHERE rowid>?1",
        [last],
        |r| r.get::<_, i64>(0),
    )? as usize)
}

#[cfg(test)]
mod tests;
