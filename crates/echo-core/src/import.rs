//! 数据合并导入：把 `echo-export.json` 里的记录并入当前数据库，保留已有数据。
//!
//! 合并口径（面向换机、数据丢失后回填，重复导入同一文件应保持幂等）：
//! - 应用按 `exe_path`（大小写不敏感）匹配；不存在则新建（无图标、不继承导出里的排除标记），
//!   已存在则保留本机图标和排除状态，只补空的 `display_name`、取更早的 `first_seen`；
//! - `focus_span` / `presence_span` 按应用（或状态）做区间并集：重复导入不会翻倍，
//!   导出里的完整区间还能补上当前库里被截断的部分；
//! - `input_minute` / `key_hour` / `shortcut_day` 按主键逐列取较大值：重复导入幂等，
//!   也能补回丢失或残缺的计数（跨设备同一分钟的计数不会相加）；
//! - `achievement` 取较大进度和最早解锁时间，`ritual_log` 按主键去重；
//! - `sys_event` / `notification_log` 按完整行去重；
//! - `meta` 不合并：当前安装的版本、安装日期、欢迎标记、成就游标和暂停状态都保持原样。

use std::collections::{HashMap, HashSet};
use std::error::Error as StdError;
use std::fmt;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::{Map, Value};

use crate::db::DbError;
use crate::model::AppId;

#[derive(Debug)]
pub enum ImportError {
    Json(serde_json::Error),
    Db(DbError),
    /// 文件结构或字段不符合 Echo 导出格式
    Format(String),
}

impl fmt::Display for ImportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ImportError::Json(e) => write!(f, "不是有效的 JSON：{e}"),
            ImportError::Db(e) => write!(f, "{e}"),
            ImportError::Format(msg) => write!(f, "{msg}"),
        }
    }
}

impl StdError for ImportError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            ImportError::Json(e) => Some(e),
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

/// 解析 JSON 文本并合并进 `conn`。整次导入在一个事务里完成，失败时数据库不变。
pub fn import_json_str(conn: &Connection, text: &str) -> Result<ImportSummary, ImportError> {
    let root: Value = serde_json::from_str(text)?;
    import_json(conn, &root)
}

/// 把 Echo 导出的 JSON 对象合并进 `conn`（见模块文档的合并口径）。
pub fn import_json(conn: &Connection, root: &Value) -> Result<ImportSummary, ImportError> {
    if root.get("app").and_then(Value::as_str) != Some("Echo") {
        return Err(ImportError::Format(
            "不是 Echo 导出的 JSON（缺少 app: Echo）".into(),
        ));
    }
    let tables = root
        .get("tables")
        .and_then(Value::as_object)
        .ok_or_else(|| ImportError::Format("文件缺少 tables 对象".into()))?;
    let app_values = tables
        .get("app")
        .and_then(Value::as_array)
        .ok_or_else(|| ImportError::Format("文件缺少应用列表（tables.app）".into()))?;

    let apps = parse_apps(app_values)?;
    let focus_rows = parse_focus(table(tables, "focus_span")?)?;
    let presence_rows = parse_presence(table(tables, "presence_span")?)?;
    let input_rows = parse_input(table(tables, "input_minute")?)?;
    let key_rows = parse_key_hours(table(tables, "key_hour")?)?;
    let shortcut_rows = parse_shortcuts(table(tables, "shortcut_day")?)?;
    let event_rows = parse_sys_events(table(tables, "sys_event")?)?;
    let achievement_rows = parse_achievements(table(tables, "achievement")?)?;
    let ritual_rows = parse_rituals(table(tables, "ritual_log")?)?;
    let notification_rows = parse_notifications(table(tables, "notification_log")?)?;

    let tx = conn.unchecked_transaction()?;
    let mut summary = ImportSummary::default();
    let app_map = merge_apps(&tx, &apps, &mut summary)?;

    merge_focus(&tx, &app_map, &focus_rows)?;
    summary.focus_spans = focus_rows.len();
    merge_presence(&tx, &presence_rows)?;
    summary.presence_spans = presence_rows.len();
    merge_input(&tx, &app_map, &input_rows)?;
    summary.input_minutes = input_rows.len();
    merge_key_hours(&tx, &key_rows)?;
    summary.key_hours = key_rows.len();
    merge_shortcuts(&tx, &shortcut_rows)?;
    summary.shortcuts = shortcut_rows.len();
    merge_sys_events(&tx, &event_rows)?;
    summary.sys_events = event_rows.len();
    merge_achievements(&tx, &achievement_rows)?;
    summary.achievements = achievement_rows.len();
    merge_rituals(&tx, &ritual_rows)?;
    summary.rituals = ritual_rows.len();
    merge_notifications(&tx, &notification_rows)?;
    summary.notifications = notification_rows.len();

    tx.commit()?;
    Ok(summary)
}

fn table<'a>(tables: &'a Map<String, Value>, name: &str) -> Result<&'a [Value], ImportError> {
    match tables.get(name) {
        None => Ok(&[]),
        Some(Value::Array(rows)) => Ok(rows),
        Some(_) => Err(ImportError::Format(format!(
            "tables.{name} 不是数组，文件可能已损坏"
        ))),
    }
}

fn obj<'a>(
    rows: &'a [Value],
    table: &str,
    index: usize,
) -> Result<&'a Map<String, Value>, ImportError> {
    rows[index]
        .as_object()
        .ok_or_else(|| ImportError::Format(format!("{table} 第 {} 行不是对象", index + 1)))
}

fn int(o: &Map<String, Value>, table: &str, row: usize, col: &str) -> Result<i64, ImportError> {
    o.get(col)
        .and_then(Value::as_i64)
        .ok_or_else(|| ImportError::Format(format!("{table} 第 {} 行缺少整数列 {col}", row + 1)))
}

fn opt_int(
    o: &Map<String, Value>,
    table: &str,
    row: usize,
    col: &str,
) -> Result<Option<i64>, ImportError> {
    match o.get(col) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_i64().map(Some).ok_or_else(|| {
            ImportError::Format(format!("{table} 第 {} 行的 {col} 不是整数", row + 1))
        }),
    }
}

fn text(o: &Map<String, Value>, table: &str, row: usize, col: &str) -> Result<String, ImportError> {
    o.get(col)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| ImportError::Format(format!("{table} 第 {} 行缺少文本列 {col}", row + 1)))
}

fn opt_text(
    o: &Map<String, Value>,
    table: &str,
    row: usize,
    col: &str,
) -> Result<Option<String>, ImportError> {
    match o.get(col) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(ImportError::Format(format!(
            "{table} 第 {} 行的 {col} 不是文本",
            row + 1
        ))),
    }
}

struct AppRow {
    id: i64,
    exe_path: String,
    exe_name: String,
    display_name: Option<String>,
    first_seen: i64,
}

struct FocusRow {
    app_id: i64,
    start: i64,
    end: i64,
}

struct PresenceRow {
    start: i64,
    end: i64,
    state: i64,
}

struct InputRow {
    minute: i64,
    app_id: i64,
    keys: i64,
    lclick: i64,
    rclick: i64,
    mclick: i64,
    scroll: i64,
    mouse_mm: i64,
}

struct KeyHourRow {
    hour: i64,
    vk: i64,
    count: i64,
}

struct ShortcutRow {
    day: String,
    combo: String,
    count: i64,
}

struct AchievementRow {
    id: String,
    progress: Option<i64>,
    unlocked_at: Option<i64>,
}

struct SysEventRow {
    ts: i64,
    kind: i64,
}

struct NotificationRow {
    ts: i64,
    kind: String,
    title: String,
    body: String,
}

struct RitualRow {
    day: String,
    kind: String,
}

fn parse_apps(rows: &[Value]) -> Result<Vec<AppRow>, ImportError> {
    let mut out = Vec::with_capacity(rows.len());
    let mut ids = HashSet::new();
    for i in 0..rows.len() {
        let o = obj(rows, "app", i)?;
        let id = int(o, "app", i, "id")?;
        if !ids.insert(id) {
            return Err(ImportError::Format(format!("app 表里应用 id {id} 重复")));
        }
        let exe_path = text(o, "app", i, "exe_path")?;
        if exe_path.trim().is_empty() {
            return Err(ImportError::Format(format!(
                "app 第 {} 行的 exe_path 为空",
                i + 1
            )));
        }
        let exe_name = text(o, "app", i, "exe_name")?;
        let display_name = opt_text(o, "app", i, "display_name")?;
        let first_seen = int(o, "app", i, "first_seen")?;
        out.push(AppRow {
            id,
            exe_path,
            exe_name,
            display_name,
            first_seen,
        });
    }
    Ok(out)
}

fn parse_focus(rows: &[Value]) -> Result<Vec<FocusRow>, ImportError> {
    let mut out = Vec::with_capacity(rows.len());
    for i in 0..rows.len() {
        let o = obj(rows, "focus_span", i)?;
        let start = int(o, "focus_span", i, "start_ts")?;
        let end = int(o, "focus_span", i, "end_ts")?;
        if end <= start {
            return Err(ImportError::Format(format!(
                "focus_span 第 {} 行的区间无效（end_ts <= start_ts）",
                i + 1
            )));
        }
        out.push(FocusRow {
            app_id: int(o, "focus_span", i, "app_id")?,
            start,
            end,
        });
    }
    Ok(out)
}

fn parse_presence(rows: &[Value]) -> Result<Vec<PresenceRow>, ImportError> {
    let mut out = Vec::with_capacity(rows.len());
    for i in 0..rows.len() {
        let o = obj(rows, "presence_span", i)?;
        let start = int(o, "presence_span", i, "start_ts")?;
        let end = int(o, "presence_span", i, "end_ts")?;
        if end <= start {
            return Err(ImportError::Format(format!(
                "presence_span 第 {} 行的区间无效（end_ts <= start_ts）",
                i + 1
            )));
        }
        let state = int(o, "presence_span", i, "state")?;
        if state != 0 && state != 1 {
            return Err(ImportError::Format(format!(
                "presence_span 第 {} 行的 state 不是 0 或 1",
                i + 1
            )));
        }
        out.push(PresenceRow { start, end, state });
    }
    Ok(out)
}

fn parse_input(rows: &[Value]) -> Result<Vec<InputRow>, ImportError> {
    let mut out = Vec::with_capacity(rows.len());
    for i in 0..rows.len() {
        let o = obj(rows, "input_minute", i)?;
        out.push(InputRow {
            minute: int(o, "input_minute", i, "minute_ts")?,
            app_id: int(o, "input_minute", i, "app_id")?,
            keys: int(o, "input_minute", i, "keys")?,
            lclick: int(o, "input_minute", i, "lclick")?,
            rclick: int(o, "input_minute", i, "rclick")?,
            mclick: int(o, "input_minute", i, "mclick")?,
            scroll: int(o, "input_minute", i, "scroll")?,
            mouse_mm: int(o, "input_minute", i, "mouse_mm")?,
        });
    }
    Ok(out)
}

fn parse_key_hours(rows: &[Value]) -> Result<Vec<KeyHourRow>, ImportError> {
    let mut out = Vec::with_capacity(rows.len());
    for i in 0..rows.len() {
        let o = obj(rows, "key_hour", i)?;
        out.push(KeyHourRow {
            hour: int(o, "key_hour", i, "hour_ts")?,
            vk: int(o, "key_hour", i, "vk")?,
            count: int(o, "key_hour", i, "count")?,
        });
    }
    Ok(out)
}

fn parse_shortcuts(rows: &[Value]) -> Result<Vec<ShortcutRow>, ImportError> {
    let mut out = Vec::with_capacity(rows.len());
    for i in 0..rows.len() {
        let o = obj(rows, "shortcut_day", i)?;
        out.push(ShortcutRow {
            day: text(o, "shortcut_day", i, "day")?,
            combo: text(o, "shortcut_day", i, "combo")?,
            count: int(o, "shortcut_day", i, "count")?,
        });
    }
    Ok(out)
}

fn parse_sys_events(rows: &[Value]) -> Result<Vec<SysEventRow>, ImportError> {
    let mut out = Vec::with_capacity(rows.len());
    for i in 0..rows.len() {
        let o = obj(rows, "sys_event", i)?;
        out.push(SysEventRow {
            ts: int(o, "sys_event", i, "ts")?,
            kind: int(o, "sys_event", i, "kind")?,
        });
    }
    Ok(out)
}

fn parse_achievements(rows: &[Value]) -> Result<Vec<AchievementRow>, ImportError> {
    let mut out = Vec::with_capacity(rows.len());
    for i in 0..rows.len() {
        let o = obj(rows, "achievement", i)?;
        out.push(AchievementRow {
            id: text(o, "achievement", i, "id")?,
            progress: opt_int(o, "achievement", i, "progress")?,
            unlocked_at: opt_int(o, "achievement", i, "unlocked_at")?,
        });
    }
    Ok(out)
}

fn parse_rituals(rows: &[Value]) -> Result<Vec<RitualRow>, ImportError> {
    let mut out = Vec::with_capacity(rows.len());
    for i in 0..rows.len() {
        let o = obj(rows, "ritual_log", i)?;
        out.push(RitualRow {
            day: text(o, "ritual_log", i, "day")?,
            kind: text(o, "ritual_log", i, "kind")?,
        });
    }
    Ok(out)
}

fn parse_notifications(rows: &[Value]) -> Result<Vec<NotificationRow>, ImportError> {
    let mut out = Vec::with_capacity(rows.len());
    for i in 0..rows.len() {
        let o = obj(rows, "notification_log", i)?;
        out.push(NotificationRow {
            ts: int(o, "notification_log", i, "ts")?,
            kind: text(o, "notification_log", i, "kind")?,
            title: text(o, "notification_log", i, "title")?,
            body: text(o, "notification_log", i, "body")?,
        });
    }
    Ok(out)
}

fn merge_apps(
    tx: &Transaction,
    rows: &[AppRow],
    summary: &mut ImportSummary,
) -> Result<HashMap<i64, AppId>, ImportError> {
    let mut map = HashMap::with_capacity(rows.len());
    for row in rows {
        let existing: Option<(AppId, Option<String>, i64)> = tx
            .query_row(
                "SELECT id, display_name, first_seen FROM app WHERE exe_path = ?1",
                [&row.exe_path],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let id = match existing {
            Some((id, display_name, _)) => {
                // 图标和 excluded 归本机所有，不被导出覆盖；只补空显示名、保留更早的首次出现时间。
                tx.execute(
                    "UPDATE app SET display_name = COALESCE(display_name, ?2),
                                    first_seen = CASE WHEN ?3 < first_seen THEN ?3 ELSE first_seen END
                     WHERE id = ?1",
                    params![id, display_name.or(row.display_name.clone()), row.first_seen],
                )?;
                summary.apps_matched += 1;
                id
            }
            None => {
                tx.execute(
                    "INSERT INTO app(exe_path, exe_name, display_name, icon, excluded, first_seen)
                     VALUES (?1, ?2, ?3, NULL, 0, ?4)",
                    params![row.exe_path, row.exe_name, row.display_name, row.first_seen],
                )?;
                summary.apps_added += 1;
                tx.last_insert_rowid()
            }
        };
        map.insert(row.id, id);
    }
    Ok(map)
}

fn map_app(map: &HashMap<i64, AppId>, id: i64) -> Result<AppId, ImportError> {
    map.get(&id)
        .copied()
        .ok_or_else(|| ImportError::Format(format!("数据行引用了不存在的应用 id {id}")))
}

/// 把区间按起点排序并合并重叠或首尾相接的部分。
fn merge_intervals(mut spans: Vec<(i64, i64)>) -> Vec<(i64, i64)> {
    spans.sort_unstable();
    let mut out: Vec<(i64, i64)> = Vec::with_capacity(spans.len());
    for (start, end) in spans {
        if let Some(last) = out.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
        } else {
            out.push((start, end));
        }
    }
    out
}

fn load_intervals(tx: &Transaction, sql: &str, key: i64) -> Result<Vec<(i64, i64)>, ImportError> {
    let mut stmt = tx.prepare(sql)?;
    let rows = stmt.query_map([key], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn merge_focus(
    tx: &Transaction,
    map: &HashMap<i64, AppId>,
    rows: &[FocusRow],
) -> Result<(), ImportError> {
    let mut by_app: HashMap<AppId, Vec<(i64, i64)>> = HashMap::new();
    for row in rows {
        let app = map_app(map, row.app_id)?;
        by_app.entry(app).or_default().push((row.start, row.end));
    }
    for (app, mut incoming) in by_app {
        let mut all = load_intervals(
            tx,
            "SELECT start_ts, end_ts FROM focus_span WHERE app_id = ?1",
            app,
        )?;
        all.append(&mut incoming);
        let merged = merge_intervals(all);
        tx.execute("DELETE FROM focus_span WHERE app_id = ?1", [app])?;
        let mut ins =
            tx.prepare("INSERT INTO focus_span(app_id, start_ts, end_ts) VALUES (?1, ?2, ?3)")?;
        for (start, end) in merged {
            ins.execute(params![app, start, end])?;
        }
    }
    Ok(())
}

fn merge_presence(tx: &Transaction, rows: &[PresenceRow]) -> Result<(), ImportError> {
    let mut by_state: HashMap<i64, Vec<(i64, i64)>> = HashMap::new();
    for row in rows {
        by_state
            .entry(row.state)
            .or_default()
            .push((row.start, row.end));
    }
    for (state, mut incoming) in by_state {
        let mut all = load_intervals(
            tx,
            "SELECT start_ts, end_ts FROM presence_span WHERE state = ?1",
            state,
        )?;
        all.append(&mut incoming);
        let merged = merge_intervals(all);
        tx.execute("DELETE FROM presence_span WHERE state = ?1", [state])?;
        let mut ins =
            tx.prepare("INSERT INTO presence_span(start_ts, end_ts, state) VALUES (?1, ?2, ?3)")?;
        for (start, end) in merged {
            ins.execute(params![start, end, state])?;
        }
    }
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
           mouse_mm = MAX(mouse_mm, excluded.mouse_mm)",
    )?;
    for row in rows {
        let app = map_app(map, row.app_id)?;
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
         ON CONFLICT(hour_ts, vk) DO UPDATE SET count = MAX(count, excluded.count)",
    )?;
    for row in rows {
        stmt.execute(params![row.hour, row.vk, row.count])?;
    }
    Ok(())
}

fn merge_shortcuts(tx: &Transaction, rows: &[ShortcutRow]) -> Result<(), ImportError> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO shortcut_day(day, combo, count) VALUES (?1, ?2, ?3)
         ON CONFLICT(day, combo) DO UPDATE SET count = MAX(count, excluded.count)",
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
                              ELSE MIN(unlocked_at, excluded.unlocked_at) END",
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

fn merge_notifications(tx: &Transaction, rows: &[NotificationRow]) -> Result<(), ImportError> {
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
    Ok(())
}

#[cfg(test)]
mod tests;
