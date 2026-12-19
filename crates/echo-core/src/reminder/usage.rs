//! 应用额度用的「各应用今日时长」：按 exe 名汇总（同名不同路径的 exe 合在一起，和 `AppLimit.exe_name` 对应）。

use rusqlite::{Connection, params};

use crate::db::Result;
use crate::model::TimeRange;

/// 区间内各 exe 名的前台秒数（只含 `names` 里列出的，大小写不敏感；`names` 为空时返回空）。
///
/// daemon 只在配置了应用额度时调用，并且每次落盘后才重新查一次。
pub fn app_usage_by_exe(
    conn: &Connection,
    range: TimeRange,
    names: &[&str],
) -> Result<Vec<(String, i64)>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare_cached(
        "SELECT a.exe_name, SUM(MIN(f.end_ts, ?2) - MAX(f.start_ts, ?1))
         FROM focus_span f JOIN app a ON a.id = f.app_id
         WHERE a.excluded = 0 AND f.start_ts < ?2 AND f.end_ts > ?1
         GROUP BY a.exe_name COLLATE NOCASE",
    )?;
    let rows = stmt.query_map(params![range.start, range.end], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (exe, secs) = row?;
        if names
            .iter()
            .any(|n| n.trim().eq_ignore_ascii_case(exe.trim()))
        {
            out.push((exe, secs));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Db;
    use crate::model::*;
    use crate::testutil::*;
    use time::macros::datetime;

    #[test]
    fn sums_by_exe_name_clipped_to_range() {
        let mut db = Db::open_in_memory().unwrap();
        let a = mk_app(&db, "Game.exe");
        let b = mk_app(&db, "code.exe");
        write(
            &mut db,
            FlushBatch {
                focus: vec![
                    focus(a, datetime!(2026-12-11 03:00), datetime!(2026-12-11 05:00)),
                    focus(b, datetime!(2026-12-11 09:00), datetime!(2026-12-11 09:30)),
                    focus(a, datetime!(2026-12-11 10:00), datetime!(2026-12-11 10:10)),
                ],
                ..Default::default()
            },
        );
        let range = TimeRange::new(
            local(datetime!(2026-12-11 04:00)),
            local(datetime!(2026-12-12 04:00)),
        );
        let v = app_usage_by_exe(db.conn(), range, &["game.EXE"]).unwrap();
        assert_eq!(v, vec![("Game.exe".to_string(), 3600 + 600)]);
        assert!(app_usage_by_exe(db.conn(), range, &[]).unwrap().is_empty());
        assert!(
            app_usage_by_exe(db.conn(), range, &["none.exe"])
                .unwrap()
                .is_empty()
        );
    }
}
