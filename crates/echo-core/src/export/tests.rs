use super::*;
use crate::model::*;
use crate::testutil::*;
use time::macros::datetime;

fn sample() -> (Db, AppId) {
    let mut db = Db::open_in_memory().unwrap();
    let a = db
        .ensure_app(
            &NewApp {
                exe_path: "C:\\X\\a,\"b\".exe".into(),
                exe_name: "a.exe".into(),
                display_name: Some("应用 A".into()),
                icon: Some(vec![1, 2, 3]),
            },
            5,
        )
        .unwrap();
    write(
        &mut db,
        FlushBatch {
            focus: vec![focus(
                a,
                datetime!(2026-12-11 09:00),
                datetime!(2026-12-11 10:00),
            )],
            key_hours: vec![KeyHourCount {
                hour_ts: 3600,
                vk: 0x41,
                count: 3,
            }],
            shortcuts: vec![ShortcutCount {
                day: "2026-12-11".into(),
                combo: "Ctrl+C".into(),
                count: 2,
            }],
            ..Default::default()
        },
    );
    db.mark_ritual("2026-12-11", "morning").unwrap();
    db.meta_set("achievements.state", "{}").unwrap();
    (db, a)
}

fn tmp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("echo-export-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

#[test]
fn csv_export_writes_every_table() {
    let (db, _) = sample();
    let dir = tmp("csv");
    let files = export_csv(db.conn(), &dir).unwrap();
    assert_eq!(files.len(), DATA_TABLES.len() + 1);
    let app = std::fs::read_to_string(dir.join("app.csv")).unwrap();
    let app = app.trim_start_matches('\u{FEFF}');
    let mut lines = app.lines();
    assert_eq!(
        lines.next().unwrap(),
        "id,exe_path,exe_name,display_name,excluded,first_seen"
    );
    // 逗号和引号被正确转义，图标不导出
    assert_eq!(
        lines.next().unwrap(),
        "1,\"C:\\X\\a,\"\"b\"\".exe\",a.exe,应用 A,0,5"
    );
    let keys = std::fs::read_to_string(dir.join("key_hour.csv")).unwrap();
    assert!(keys.contains("hour_ts,vk,count"));
    assert!(keys.contains("3600,65,3"));
    let rituals = std::fs::read_to_string(dir.join("ritual_log.csv")).unwrap();
    assert!(rituals.contains("2026-12-11,morning"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn json_export_is_one_object() {
    let (db, a) = sample();
    let v = export_json_value(db.conn(), 42).unwrap();
    assert_eq!(v["exported_at"], 42);
    assert_eq!(v["tables"]["app"][0]["id"], a);
    assert_eq!(v["tables"]["app"][0]["display_name"], "应用 A");
    assert!(v["tables"]["app"][0].get("icon").is_none());
    assert_eq!(v["tables"]["focus_span"].as_array().unwrap().len(), 1);
    assert_eq!(v["tables"]["shortcut_day"][0]["combo"], "Ctrl+C");
    let dir = tmp("json");
    let path = export_json(db.conn(), &dir, 42).unwrap();
    let back: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(back, v);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn delete_all_keeps_schema_and_install_date() {
    let (mut db, _) = sample();
    let installed = db.installed_at().unwrap();
    db.meta_set("daemon.paused_until", "1234").unwrap();
    db.meta_set("reminder.state", "{}").unwrap();
    delete_all_data(&db).unwrap();
    assert_eq!(
        db.meta_get("daemon.paused_until").unwrap().as_deref(),
        Some("1234")
    );
    assert_eq!(db.meta_get("reminder.state").unwrap(), None);
    for t in DATA_TABLES {
        let n: i64 = db
            .conn()
            .query_row(&format!("SELECT COUNT(*) FROM {t}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0, "{t} 应该被清空");
    }
    assert_eq!(db.installed_at().unwrap(), installed);
    assert_eq!(db.schema_version().unwrap(), crate::db::SCHEMA_VERSION);
    assert_eq!(db.meta_get("achievements.state").unwrap(), None);
    // 清空后可以继续正常写入
    let b = mk_app(&db, "b.exe");
    write(
        &mut db,
        FlushBatch {
            focus: vec![focus(
                b,
                datetime!(2026-12-12 09:00),
                datetime!(2026-12-12 09:30),
            )],
            ..Default::default()
        },
    );
}

#[test]
fn exclude_by_exe_and_sync_with_config() {
    let (db, a) = sample();
    let b = mk_app(&db, "B.EXE");
    assert_eq!(set_excluded_by_exe(db.conn(), "A.exe", true).unwrap(), 1);
    assert!(db.app(a).unwrap().unwrap().excluded);
    let mut record = crate::config::Record {
        excluded_apps: vec!["b.exe".into()],
        ..Default::default()
    };
    assert_eq!(sync_excluded(db.conn(), &record).unwrap(), 2);
    assert!(!db.app(a).unwrap().unwrap().excluded);
    assert!(db.app(b).unwrap().unwrap().excluded);
    assert_eq!(sync_excluded(db.conn(), &record).unwrap(), 0);

    record.allowlist_enabled = true;
    let range = TimeRange::new(0, 2_000_000_000);
    assert_eq!(sync_excluded(db.conn(), &record).unwrap(), 1);
    assert_eq!(crate::stats::screen_secs(db.conn(), range).unwrap(), 0);
    assert!(record.is_excluded("new.exe"));
    record.app_list_mut().push(" b.Exe ".into());
    assert_eq!(sync_excluded(db.conn(), &record).unwrap(), 1);
    assert!(!db.app(b).unwrap().unwrap().excluded);
    assert!(db.app(a).unwrap().unwrap().excluded);
    record.allowlist_enabled = false;
    assert_eq!(sync_excluded(db.conn(), &record).unwrap(), 2);
    assert!(db.app(b).unwrap().unwrap().excluded);
    assert_eq!(crate::stats::screen_secs(db.conn(), range).unwrap(), 3600);
}

#[test]
fn failed_write_keeps_previous_export() {
    let dir = tmp("interrupted");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("echo-export.json");
    std::fs::write(&path, "before").unwrap();
    let result = write_export(&path, |w| {
        w.write_all(b"partial")?;
        Err(io::Error::other("test").into())
    });
    assert!(result.is_err());
    assert_eq!(std::fs::read_to_string(path).unwrap(), "before");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    std::fs::remove_dir_all(dir).unwrap();
}
