use super::*;
use crate::Db;
use crate::export::export_json_value;
use crate::model::*;
use crate::testutil::*;
use time::macros::datetime;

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

    // 前台区间：本机 09:00–09:30 与导出的 09:00–10:00 取并集，得到一条完整区间；游戏新建一条。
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
        vec![(
            local(datetime!(2026-12-11 09:00)),
            local(datetime!(2026-12-11 10:00))
        )]
    );
    assert_eq!(count(&target, "focus_span"), 2);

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
    let second = import_json(target.conn(), &value).unwrap();
    assert_eq!(second.apps_added, 0);
    assert_eq!(second.apps_matched, 2);
    assert_eq!(count(&target, "focus_span"), 2);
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
        Err(ImportError::Format(_))
    ));

    let source = seed_source();
    let mut value = export_json_value(source.conn(), 42).unwrap();
    value["tables"]["focus_span"][0]["app_id"] = serde_json::json!(999);
    let err = import_json(target.conn(), &value);
    assert!(matches!(err, Err(ImportError::Format(_))));

    // 失败发生在事务中途（应用已插入后）：整次导入回滚，原有数据不变。
    assert_eq!(count(&target, "app"), 1);
    assert_eq!(count(&target, "focus_span"), 1);
    assert_eq!(target.installed_at().unwrap(), installed);
}
