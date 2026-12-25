use super::*;
use crate::Db;
use crate::export::export_json_value;
use crate::model::*;
use crate::testutil::*;
use time::macros::datetime;

fn import_json(conn: &Connection, value: &serde_json::Value) -> Result<ImportSummary, ImportError> {
    import_json_str(conn, &value.to_string())
}

fn import_json_str(conn: &Connection, text: &str) -> Result<ImportSummary, ImportError> {
    let prepared = serde_json::from_str::<Export>(text)?.validate()?;
    let tx = conn.unchecked_transaction()?;
    let summary = prepared.merge(&tx, &Record::default())?;
    tx.commit()?;
    Ok(summary)
}

fn count(db: &Db, table: &str) -> i64 {
    db.conn()
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}

fn seed_source() -> Db {
    let mut db = Db::open_in_memory().unwrap();
    let a = db
        .ensure_app(
            &NewApp {
                exe_path: r"C:\Apps\code.exe".into(),
                exe_name: "code.exe".into(),
                display_name: Some("VS Code".into()),
                icon: Some(vec![1, 2, 3]),
            },
            5,
        )
        .unwrap();
    let b = db
        .ensure_app(
            &NewApp {
                exe_path: r"C:\Apps\game.exe".into(),
                exe_name: "game.exe".into(),
                display_name: None,
                icon: None,
            },
            5,
        )
        .unwrap();
    write(
        &mut db,
        FlushBatch {
            focus: vec![
                focus(a, datetime!(2026-12-11 09:00), datetime!(2026-12-11 09:30)),
                focus(a, datetime!(2026-12-11 09:30), datetime!(2026-12-11 10:00)),
                focus(b, datetime!(2026-12-11 10:10), datetime!(2026-12-11 10:40)),
            ],
            presence: vec![
                PresenceSpan {
                    start_ts: local(datetime!(2026-12-11 08:50)),
                    end_ts: local(datetime!(2026-12-11 10:50)),
                    state: PresenceState::Active,
                },
                PresenceSpan {
                    start_ts: local(datetime!(2026-12-11 10:50)),
                    end_ts: local(datetime!(2026-12-11 11:20)),
                    state: PresenceState::Away,
                },
            ],
            input: vec![
                input(
                    a,
                    datetime!(2026-12-11 09:05),
                    InputCounts {
                        keys: 10,
                        lclick: 2,
                        rclick: 1,
                        mclick: 0,
                        scroll: 3,
                        mouse_mm: 400,
                    },
                ),
                input(
                    b,
                    datetime!(2026-12-11 10:15),
                    InputCounts {
                        keys: 28,
                        lclick: 6,
                        ..Default::default()
                    },
                ),
            ],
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
            sys_events: vec![
                SysEvent {
                    ts: 1000,
                    kind: SysEventKind::Unlock,
                },
                SysEvent {
                    ts: 2000,
                    kind: SysEventKind::Lock,
                },
            ],
        },
    );
    db.mark_ritual("2026-12-11", "morning").unwrap();
    db.conn()
        .execute(
            "INSERT INTO achievement(id, progress, unlocked_at) VALUES ('first_echo', 1, 100)",
            [],
        )
        .unwrap();
    db.conn()
        .execute(
            "INSERT INTO notification_log(ts, kind, title, body) VALUES (123, 'eye', '看看远处', '20 秒')",
            [],
        )
        .unwrap();
    db.meta_set("installed_at", "111").unwrap();
    db
}

#[test]
fn merges_export_into_existing_db_and_is_idempotent() {
    let source = seed_source();
    let value = export_json_value(source.conn(), 42).unwrap();

    let mut target = Db::open_in_memory().unwrap();
    // 本机已有同名应用（路径大小写不同、有图标、被排除），且只保留了被截断的前半段区间和更小的计数。
    let a = target
        .ensure_app(
            &NewApp {
                exe_path: r"c:\apps\CODE.exe".into(),
                exe_name: "code.exe".into(),
                display_name: None,
                icon: Some(vec![9, 9]),
            },
            1,
        )
        .unwrap();
    target.set_app_excluded(a, true).unwrap();
    write(
        &mut target,
        FlushBatch {
            focus: vec![focus(
                a,
                datetime!(2026-12-11 09:00),
                datetime!(2026-12-11 09:30),
            )],
            input: vec![input(
                a,
                datetime!(2026-12-11 09:05),
                InputCounts {
                    keys: 3,
                    lclick: 2,
                    scroll: 1,
                    ..Default::default()
                },
            )],
            key_hours: vec![KeyHourCount {
                hour_ts: 3600,
                vk: 0x41,
                count: 1,
            }],
            sys_events: vec![SysEvent {
                ts: 1000,
                kind: SysEventKind::Unlock,
            }],
            ..Default::default()
        },
    );
    target.meta_set("installed_at", "222").unwrap();

    let first = import_json(target.conn(), &value).unwrap();
    assert_eq!(first.apps_added, 1);
    assert_eq!(first.apps_matched, 1);
    assert_eq!(first.focus_spans, 2);
    assert_eq!(first.input_minutes, 2);

    // 应用：匹配到的保留本机图标、排除状态和安装信息，只补空显示名；新应用图标为空。
    let apps = target.apps().unwrap();
    assert_eq!(apps.len(), 2);
    let code = apps.iter().find(|x| x.id == a).unwrap();
    assert_eq!(code.display_name.as_deref(), Some("VS Code"));
    assert!(code.excluded);
    assert_eq!(target.app_icon(a).unwrap(), Some(vec![9, 9]));
    let game = apps.iter().find(|x| x.exe_name == "game.exe").unwrap();
    assert_eq!(game.display_name, None);
    assert!(!game.excluded);
    assert!(target.app_icon(game.id).unwrap().is_none());

    // 前台区间：本机 09:00–09:30 与导出的 09:00–10:00 只补缺失的后半段；游戏新建一条。
    let code_spans: Vec<(i64, i64)> = target
        .conn()
        .prepare("SELECT start_ts, end_ts FROM focus_span WHERE app_id = ?1 ORDER BY start_ts")
        .unwrap()
        .query_map([a], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        code_spans,
        vec![
            (
                local(datetime!(2026-12-11 09:00)),
                local(datetime!(2026-12-11 09:30))
            ),
            (
                local(datetime!(2026-12-11 09:30)),
                local(datetime!(2026-12-11 10:00))
            )
        ]
    );
    assert_eq!(count(&target, "focus_span"), 3);

    // 计数类取较大值：本机的缺失/偏小被导出补全，而不是累加。
    let row: (i64, i64, i64, i64) = target
        .conn()
        .query_row(
            "SELECT keys, lclick, rclick, mouse_mm FROM input_minute WHERE app_id = ?1",
            [a],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(row, (10, 2, 1, 400));
    let keys: i64 = target
        .conn()
        .query_row(
            "SELECT count FROM key_hour WHERE hour_ts = 3600 AND vk = 0x41",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(keys, 3);
    let shortcut: i64 = target
        .conn()
        .query_row(
            "SELECT count FROM shortcut_day WHERE day = '2026-12-11' AND combo = 'Ctrl+C'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(shortcut, 2);

    // 事件 / 通知按完整行去重（本机已有的 Unlock 不重复）；成就和仪式补齐；meta 保持本机原样。
    assert_eq!(count(&target, "sys_event"), 2);
    assert_eq!(count(&target, "notification_log"), 1);
    assert_eq!(count(&target, "achievement"), 1);
    assert_eq!(count(&target, "ritual_log"), 1);
    assert_eq!(count(&target, "presence_span"), 2);
    assert_eq!(target.installed_at().unwrap(), Some(222));

    // 再次导入同一个文件：没有新增，数据完全不变。
    let before = export_json_value(target.conn(), 42).unwrap();
    let second = import_json(target.conn(), &value).unwrap();
    assert_eq!(second.added + second.merged, 0);
    assert_eq!(second.skipped, first.added + first.merged + first.skipped);
    let after = export_json_value(target.conn(), 42).unwrap();
    for table in ["input_minute", "shortcut_day", "key_hour"] {
        assert_eq!(before["tables"][table], after["tables"][table]);
    }
    assert_eq!(before, after);
    assert_eq!(second.apps_added, 0);
    assert_eq!(second.apps_matched, 2);
    assert_eq!(count(&target, "focus_span"), 3);
    assert_eq!(count(&target, "presence_span"), 2);
    assert_eq!(count(&target, "input_minute"), 2);
    assert_eq!(count(&target, "key_hour"), 1);
    assert_eq!(count(&target, "shortcut_day"), 1);
    assert_eq!(count(&target, "sys_event"), 2);
    assert_eq!(count(&target, "notification_log"), 1);
}

#[test]
fn rejects_bad_format_without_changing_data() {
    let mut target = Db::open_in_memory().unwrap();
    let a = mk_app(&target, "a.exe");
    write(
        &mut target,
        FlushBatch {
            focus: vec![focus(
                a,
                datetime!(2026-12-11 09:00),
                datetime!(2026-12-11 09:30),
            )],
            ..Default::default()
        },
    );

    let installed = target.installed_at().unwrap();
    assert!(matches!(
        import_json_str(target.conn(), "not json"),
        Err(ImportError::Json(_))
    ));
    assert!(matches!(
        import_json_str(target.conn(), r#"{"app":"Other","tables":{}}"#),
        Err(ImportError::Json(_))
    ));

    let source = seed_source();
    let mut value = export_json_value(source.conn(), 42).unwrap();
    value["tables"]["focus_span"][0]["app_id"] = serde_json::json!(999);
    let err = import_json(target.conn(), &value);
    assert!(matches!(err, Err(ImportError::Format(_))));

    // 预检失败，原有数据不变。
    assert_eq!(count(&target, "app"), 1);
    assert_eq!(count(&target, "focus_span"), 1);
    assert_eq!(target.installed_at().unwrap(), installed);
}

#[test]
fn reject_malformed_rows_before_writing() {
    let source = seed_source();
    let original = export_json_value(source.conn(), 42).unwrap();
    use serde_json::json;
    for (table, column, value) in [
        ("app", "id", json!(0)),
        ("app", "exe_name", json!("other.exe")),
        ("focus_span", "end_ts", json!(i64::MAX)),
        ("presence_span", "state", json!(2)),
        ("input_minute", "keys", json!(-1)),
        ("input_minute", "mouse_mm", json!(i64::MAX)),
        ("input_minute", "minute_ts", json!(23)),
        ("input_minute", "app_id", json!(900)),
        ("key_hour", "count", json!(-1)),
        ("key_hour", "vk", json!(999)),
        ("shortcut_day", "count", json!(i64::MAX)),
        ("shortcut_day", "day", json!("2026-02-29")),
        ("sys_event", "kind", json!(0)),
        ("achievement", "progress", json!(-10)),
        ("notification_log", "ts", json!(-1)),
    ] {
        let mut v = original.clone();
        v["tables"][table][0][column] = value;
        assert!(
            serde_json::from_value::<Export>(v)
                .unwrap()
                .validate()
                .is_err(),
            "{table}.{column}"
        );
    }
    let mut bad = original;
    for row in bad["tables"]["meta"].as_array_mut().unwrap() {
        if row["key"] == "schema_version" {
            row["value"] = json!("999");
        }
    }
    assert!(
        serde_json::from_value::<Export>(bad)
            .unwrap()
            .validate()
            .is_err()
    );
}

#[test]
fn local_focus_and_away_win_over_conflicts() {
    let source = seed_source();
    source
        .conn()
        .execute_batch(
            "
        DELETE FROM focus_span; DELETE FROM presence_span;
        INSERT INTO focus_span VALUES(1,10,50),(2,40,80);
        INSERT INTO presence_span VALUES(0,100,0),(20,60,1);
    ",
        )
        .unwrap();
    let target = Db::open_in_memory().unwrap();
    mk_app(&target, "other.exe");
    target
        .conn()
        .execute_batch(
            "
        INSERT INTO focus_span VALUES(1,20,30);
        INSERT INTO presence_span VALUES(35,45,0),(85,95,1);
    ",
        )
        .unwrap();
    let v = export_json_value(source.conn(), 42).unwrap();
    for _ in 0..2 {
        import_json(target.conn(), &v).unwrap();
        let sum = |sql: &str| {
            target
                .conn()
                .query_row(sql, [], |row| row.get::<_, i64>(0))
                .unwrap()
        };
        assert_eq!(sum("SELECT SUM(end_ts-start_ts) FROM focus_span"), 60);
        assert_eq!(
            sum("SELECT SUM(end_ts-start_ts) FROM focus_span WHERE app_id=1"),
            10
        );
        assert_eq!(
            sum("SELECT SUM(end_ts-start_ts) FROM presence_span WHERE state=0"),
            30
        );
        assert_eq!(
            sum(
                "SELECT COUNT(*) FROM focus_span a JOIN focus_span b ON a.rowid<b.rowid AND a.start_ts<b.end_ts AND b.start_ts<a.end_ts"
            ),
            0
        );
        assert_eq!(
            sum(
                "SELECT COUNT(*) FROM presence_span a JOIN focus_span b ON a.state=0 AND a.start_ts<b.end_ts AND b.start_ts<a.end_ts"
            ),
            0
        );
        assert_eq!(
            sum(
                "SELECT COUNT(*) FROM presence_span a JOIN presence_span b ON a.rowid<b.rowid AND a.start_ts<b.end_ts AND b.start_ts<a.end_ts"
            ),
            0
        );
    }
}

#[test]
fn file_roundtrip_with_backup_and_local_filter() {
    let source = seed_source();
    source
        .conn()
        .execute(
            "UPDATE app SET exe_path='C:\\Äpps\\code.exe' WHERE id=1",
            [],
        )
        .unwrap();
    let dir = std::env::temp_dir().join(format!(
        "echo-roundtrip-{}-{}",
        std::process::id(),
        time::OffsetDateTime::now_utc().unix_timestamp_nanos()
    ));
    let path = crate::export::export_json(source.conn(), &dir, 42).unwrap();
    let target = Db::open(&dir.join("test.db")).unwrap();
    target.conn().execute("INSERT INTO app(exe_path,exe_name,first_seen) VALUES('c:\\äpps\\CODE.EXE','code.exe',1)",[]).unwrap();
    target.meta_set("welcome_at", "9").unwrap();
    let before = export_json_value(target.conn(), 42).unwrap();
    let mut record = Record {
        allowlist_enabled: true,
        ..Record::default()
    };
    record.app_list_mut().push("code.exe".into());
    assert!(
        read_export(&path)
            .unwrap()
            .apply(target.conn(), &record, &path)
            .is_err()
    );
    assert_eq!(before, export_json_value(target.conn(), 42).unwrap());
    let summary = read_export(&path)
        .unwrap()
        .apply(target.conn(), &record, &dir)
        .unwrap();
    assert_eq!(summary.apps_matched, 1);
    assert_eq!(summary.apps_added, 1);
    assert!(
        target
            .apps()
            .unwrap()
            .iter()
            .find(|x| x.exe_name == "game.exe")
            .unwrap()
            .excluded
    );
    assert_eq!(
        crate::stats::screen_secs(target.conn(), TimeRange::new(0, 2_000_000_000)).unwrap(),
        3600
    );
    let backup = Connection::open(&summary.backup_path).unwrap();
    assert_eq!(before, export_json_value(&backup, 42).unwrap());
    drop(backup);
    drop(target);
    let large = dir.join("oversize.json");
    std::fs::File::create_new(&large)
        .unwrap()
        .set_len(LIMIT + 1)
        .unwrap();
    assert!(matches!(read_export(&large), Err(ImportError::Format(_))));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn sqlite_error_rolls_back_changes() {
    let target = Db::open_in_memory().unwrap();
    mk_app(&target, "existing.exe");
    target.conn().execute_batch("CREATE TRIGGER fail BEFORE INSERT ON ritual_log BEGIN SELECT RAISE(ABORT,'test'); END;").unwrap();
    let before = export_json_value(target.conn(), 42).unwrap();
    let v = export_json_value(seed_source().conn(), 42).unwrap();
    assert!(matches!(
        import_json(target.conn(), &v),
        Err(ImportError::Db(_))
    ));
    assert_eq!(before, export_json_value(target.conn(), 42).unwrap());
}

#[test]
fn refreshes_achievement_totals_and_limits_notifications() {
    use crate::achievements::{META_STATE, evaluate};
    let target = Db::open_in_memory().unwrap();
    for i in 0..KEEP_ROWS {
        target
            .conn()
            .execute(
                "INSERT INTO notification_log VALUES(?1,'test','test','test')",
                [i],
            )
            .unwrap();
    }
    let now = local(datetime!(2026-12-12 12:00));
    let start = Record::default().day_start();
    evaluate(&target, now, start, &TZ).unwrap();
    let v = export_json_value(seed_source().conn(), 42).unwrap();
    for i in 0..2 {
        let result = import_json(target.conn(), &v).unwrap();
        assert_eq!(result.notifications, usize::from(i == 0));
        assert_eq!(count(&target, "notification_log"), KEEP_ROWS);
        evaluate(&target, now + i, start, &TZ).unwrap();
        let state: serde_json::Value =
            serde_json::from_str(&target.meta_get(META_STATE).unwrap().unwrap()).unwrap();
        assert_eq!(state["totals"]["keys"], 38);
    }
}

#[test]
fn reimport_at_notification_cutoff_keeps_the_same_rows() {
    let db = Db::open_in_memory().unwrap();
    for i in 1..KEEP_ROWS {
        db.conn()
            .execute(
                "INSERT INTO notification_log VALUES(?1,'test','local','')",
                [i],
            )
            .unwrap();
    }
    let rows: Vec<_> = ["first", "second"]
        .into_iter()
        .map(|title| NotificationRow {
            ts: 0,
            kind: "test".into(),
            title: title.into(),
            body: String::new(),
        })
        .collect();
    let tx = db.conn().unchecked_transaction().unwrap();
    assert_eq!(merge_notifications(&tx, &rows).unwrap(), 1);
    assert_eq!(merge_notifications(&tx, &rows).unwrap(), 0);
    assert_eq!(
        tx.query_row("SELECT title FROM notification_log WHERE ts=0", [], |r| {
            r.get::<_, String>(0)
        })
        .unwrap(),
        "second"
    );
}

#[test]
fn windows_execution_alias_roundtrips_and_respects_both_names() {
    let source = seed_source();
    source.conn().execute(
        r"UPDATE app SET exe_path='C:\User\WindowsApps\wt.exe', exe_name='WindowsTerminal.exe' WHERE id=1", []
    ).unwrap();
    let value = export_json_value(source.conn(), 42).unwrap();
    for (names, expected) in [
        (vec![], false),
        (vec!["wt.exe"], true),
        (vec!["WindowsTerminal.exe"], true),
    ] {
        let target = Db::open_in_memory().unwrap();
        let record = Record {
            excluded_apps: names.into_iter().map(String::from).collect(),
            ..Record::default()
        };
        let tx = target.conn().unchecked_transaction().unwrap();
        serde_json::from_value::<Export>(value.clone())
            .unwrap()
            .validate()
            .unwrap()
            .merge(&tx, &record)
            .unwrap();
        assert_eq!(
            tx.query_row(
                "SELECT excluded FROM app WHERE exe_name='WindowsTerminal.exe'",
                [],
                |r| r.get::<_, bool>(0)
            )
            .unwrap(),
            expected
        );
    }
}
