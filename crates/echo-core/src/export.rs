//! 数据管理（PRODUCT 第 3 节「可带走、可清除」）：导出 CSV / JSON、删除全部数据、排除应用。
//!
//! 删除和改排除标记需要读写连接，所以由 daemon 执行（UI 通过 IPC 请求）。
//! [`delete_all_data`] 会清空 `app` 表，调用后 daemon 必须丢掉内存里缓存的 app_id 再继续记录。

use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use rusqlite::types::ValueRef;
use rusqlite::{Connection, params};
use serde_json::{Map, Value};

use crate::db::{Db, DbError};

/// 导出 / 删除涉及的数据表（不含 `meta`）。`app` 导出时不带图标。
pub const DATA_TABLES: &[&str] = &[
    "app",
    "focus_span",
    "presence_span",
    "input_minute",
    "key_hour",
    "shortcut_day",
    "sys_event",
    "achievement",
    "ritual_log",
    "notification_log",
];

/// 删除全部数据时保留的 meta 键。
/// `welcome_at`：欢迎卡片只在安装后第一次运行时出现，删除数据后不再重复。
pub const KEPT_META_KEYS: &[&str] = &[
    "schema_version",
    "installed_at",
    "welcome_at",
    "daemon.paused_until",
];

#[derive(Debug)]
pub enum ExportError {
    Db(DbError),
    Io(io::Error),
}

impl fmt::Display for ExportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExportError::Db(e) => write!(f, "{e}"),
            ExportError::Io(e) => write!(f, "写文件失败：{e}"),
        }
    }
}

impl std::error::Error for ExportError {}

impl From<DbError> for ExportError {
    fn from(e: DbError) -> Self {
        ExportError::Db(e)
    }
}
impl From<rusqlite::Error> for ExportError {
    fn from(e: rusqlite::Error) -> Self {
        ExportError::Db(DbError::Sqlite(e))
    }
}
impl From<io::Error> for ExportError {
    fn from(e: io::Error) -> Self {
        ExportError::Io(e)
    }
}

/// 每张表的导出 SQL（固定的列顺序；`app` 不带图标）。
fn select_sql(table: &str) -> String {
    match table {
        "app" => {
            "SELECT id, exe_path, exe_name, display_name, excluded, first_seen FROM app ORDER BY id"
                .to_string()
        }
        "meta" => "SELECT key, value FROM meta ORDER BY key".to_string(),
        t => format!("SELECT * FROM {t} ORDER BY rowid"),
    }
}

/// 遍历一张表：先以 `None` 调一次（表头），再逐行以 `Some(值)` 调用。
fn for_each_row(
    conn: &Connection,
    table: &str,
    mut on: impl FnMut(&[String], Option<&[ValueRef<'_>]>) -> Result<(), ExportError>,
) -> Result<(), ExportError> {
    // WITHOUT ROWID 的表不能 ORDER BY rowid，退回按主键（默认顺序）
    let sql = select_sql(table);
    let mut stmt = match conn.prepare(&sql) {
        Ok(s) => s,
        Err(_) => conn.prepare(&format!("SELECT * FROM {table}"))?,
    };
    let names: Vec<String> = stmt.column_names().map(str::to_string).collect();
    on(&names, None)?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let vals = (0..names.len())
            .map(|i| r.get_ref(i))
            .collect::<rusqlite::Result<Vec<ValueRef<'_>>>>()?;
        on(&names, Some(&vals))?;
    }
    Ok(())
}

fn csv_field(v: &ValueRef<'_>) -> String {
    let s = match v {
        ValueRef::Null => return String::new(),
        ValueRef::Integer(i) => return i.to_string(),
        ValueRef::Real(f) => return f.to_string(),
        ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
        ValueRef::Blob(_) => return String::new(),
    };
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s
    }
}

fn json_value(v: &ValueRef<'_>) -> Value {
    match v {
        ValueRef::Null | ValueRef::Blob(_) => Value::Null,
        ValueRef::Integer(i) => Value::from(*i),
        ValueRef::Real(f) => Value::from(*f),
        ValueRef::Text(t) => Value::from(String::from_utf8_lossy(t).into_owned()),
    }
}

/// 把每张数据表（以及 meta）导出成 `<dir>\<表名>.csv`（UTF-8 带 BOM，Excel 能直接打开中文）。返回写出的文件。
pub fn export_csv(conn: &Connection, dir: &Path) -> Result<Vec<PathBuf>, ExportError> {
    std::fs::create_dir_all(dir)?;
    let tx = conn.unchecked_transaction()?;
    let mut out = Vec::new();
    for table in DATA_TABLES.iter().chain(std::iter::once(&"meta")) {
        let path = dir.join(format!("{table}.csv"));
        write_export(&path, |w| {
            w.write_all("\u{FEFF}".as_bytes())?;
            for_each_row(&tx, table, |names, vals| {
                let line = match vals {
                    None => names.join(","),
                    Some(vals) => vals.iter().map(csv_field).collect::<Vec<_>>().join(","),
                };
                Ok(writeln!(w, "{line}")?)
            })?;
            Ok(())
        })?;
        out.push(path);
    }
    tx.commit()?;
    Ok(out)
}

/// 全部表导出成一个 JSON 对象：`{ "exported_at": .., "tables": { "<表名>": [ {列: 值}, .. ] } }`。
pub fn export_json_value(conn: &Connection, exported_at: i64) -> Result<Value, ExportError> {
    let tx = conn.unchecked_transaction()?;
    let mut tables = Map::new();
    for table in DATA_TABLES.iter().chain(std::iter::once(&"meta")) {
        let mut rows: Vec<Value> = Vec::new();
        for_each_row(&tx, table, |names, vals| {
            if let Some(vals) = vals {
                let obj: Map<String, Value> = names
                    .iter()
                    .cloned()
                    .zip(vals.iter().map(json_value))
                    .collect();
                rows.push(Value::Object(obj));
            }
            Ok(())
        })?;
        tables.insert((*table).to_string(), Value::Array(rows));
    }
    let mut root = Map::new();
    root.insert("app".into(), Value::from("Echo"));
    root.insert("exported_at".into(), Value::from(exported_at));
    root.insert("tables".into(), Value::Object(tables));
    tx.commit()?;
    Ok(Value::Object(root))
}

// 同目录写完再替换目标，写入失败时保留上一次导出。
fn write_export(
    path: &Path,
    write: impl FnOnce(&mut io::BufWriter<std::fs::File>) -> Result<(), ExportError>,
) -> Result<(), ExportError> {
    let tmp = path.with_added_extension(format!(
        "{}.{}.tmp",
        std::process::id(),
        time::OffsetDateTime::now_utc().unix_timestamp_nanos()
    ));
    let file = std::fs::File::create_new(&tmp)?;
    let result = (|| {
        let mut w = io::BufWriter::new(file);
        write(&mut w)?;
        w.flush()?;
        w.get_ref().sync_all()?;
        drop(w);
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
    result
}

/// 导出为 `<dir>\echo-export.json`，返回文件路径。
pub fn export_json(
    conn: &Connection,
    dir: &Path,
    exported_at: i64,
) -> Result<PathBuf, ExportError> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join("echo-export.json");
    // 表名来自固定列表。逐行序列化，避免同时保留整份 JSON 树和文本。
    write_export(&path, |w| {
        let tx = conn.unchecked_transaction()?;
        write!(
            w,
            r#"{{"app":"Echo","exported_at":{exported_at},"tables":{{"#
        )?;
        for (index, table) in DATA_TABLES
            .iter()
            .chain(std::iter::once(&"meta"))
            .enumerate()
        {
            if index > 0 {
                w.write_all(b",")?;
            }
            write!(w, r#""{table}":["#)?;
            let mut first = true;
            for_each_row(&tx, table, |names, vals| {
                if let Some(vals) = vals {
                    if !first {
                        w.write_all(b",")?;
                    }
                    first = false;
                    let row: Map<String, Value> = names
                        .iter()
                        .cloned()
                        .zip(vals.iter().map(json_value))
                        .collect();
                    serde_json::to_writer(&mut *w, &row).map_err(io::Error::other)?;
                }
                Ok(())
            })?;
            w.write_all(b"]")?;
        }
        w.write_all(b"}}")?;
        tx.commit()?;
        Ok(())
    })?;
    Ok(path)
}

/// 清空所有数据表；保留 schema 和 [`KEPT_META_KEYS`]（成就游标等其余 meta 一并清掉）。
/// 一个事务完成。调用后 daemon 需要清空内存中的 app_id 缓存。
pub fn delete_all_data(db: &Db) -> Result<(), DbError> {
    let tx = db.conn().unchecked_transaction()?;
    // 先删引用 app 的表，再删 app（外键）
    for table in DATA_TABLES.iter().rev() {
        tx.execute(&format!("DELETE FROM {table}"), [])?;
    }
    let placeholders = vec!["?"; KEPT_META_KEYS.len()].join(",");
    tx.execute(
        &format!("DELETE FROM meta WHERE key NOT IN ({placeholders})"),
        rusqlite::params_from_iter(KEPT_META_KEYS.iter()),
    )?;
    tx.commit()?;
    Ok(())
}

/// 按 exe 名（大小写不敏感）设置排除标记，返回改动的应用个数。按 id 设置用 [`Db::set_app_excluded`]。
pub fn set_excluded_by_exe(
    conn: &Connection,
    exe_name: &str,
    excluded: bool,
) -> Result<usize, DbError> {
    Ok(conn.execute(
        "UPDATE app SET excluded = ?2 WHERE exe_name = ?1 COLLATE NOCASE",
        params![exe_name.trim(), excluded],
    )?)
}

/// 让 `app.excluded` 与当前统计模式和名单一致，返回改动的行数。
pub fn sync_excluded(conn: &Connection, record: &crate::config::Record) -> Result<usize, DbError> {
    // 所有应用一起切换，避免读到只更新了一半的名单。
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let apps: Vec<(i64, String, bool)> = {
        let mut stmt = tx.prepare("SELECT id, exe_name, excluded FROM app")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let mut changed = 0;
    for (id, exe, was) in apps {
        let want = record.is_excluded(&exe);
        if want != was {
            changed += tx.execute(
                "UPDATE app SET excluded = ?2 WHERE id = ?1",
                params![id, want],
            )?;
        }
    }
    tx.commit()?;
    Ok(changed)
}

#[cfg(test)]
mod tests;
