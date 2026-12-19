use super::copy::reminder_message;
use super::ritual::*;
use super::*;
use crate::Db;
use crate::config::{AppLimit, ClockTime};
use crate::model::*;
use crate::testutil::*;
use time::macros::{date, datetime};

fn tick(now: i64, active: bool) -> Tick<'static> {
    Tick {
        now,
        active,
        away_since: None,
        dnd: DndInput::default(),
        app_usage_today: &[],
    }
}

fn shows(d: &[Decision]) -> Vec<&ReminderKind> {
    d.iter()
        .filter_map(|x| match x {
            Decision::Show(k) => Some(k),
            Decision::Defer(_) => None,
        })
        .collect()
}

/// 每分钟 tick 一次，返回所有弹出的提醒（分钟, 提醒）。
fn run(
    st: &mut ReminderState,
    cfg: &Config,
    from: i64,
    minutes: i64,
    active: impl Fn(i64) -> bool,
) -> Vec<(i64, ReminderKind)> {
    let mut out = Vec::new();
    for m in 0..=minutes {
        let d = st.tick(&tick(from + m * 60, active(m)), cfg, &TZ);
        out.extend(shows(&d).into_iter().map(|k| (m, k.clone())));
    }
    out
}

const NOON: i64 = 1_796_961_600; // 2026-12-11 12:00 +08:00

#[test]
fn sedentary_fires_after_50_minutes_and_resets_after_break() {
    assert_eq!(local(datetime!(2026-12-11 12:00)), NOON);
    let cfg = Config::default();
    let mut st = ReminderState::default();
    let got = run(&mut st, &cfg, NOON, 120, |_| true);
    assert_eq!(
        got,
        vec![
            (50, ReminderKind::Sedentary { minutes: 50 }),
            (100, ReminderKind::Sedentary { minutes: 100 })
        ]
    );
    // 中间离开 4 分钟不算休息，离开 5 分钟算
    let mut st = ReminderState::default();
    let got = run(&mut st, &cfg, NOON, 60, |m| !(20..24).contains(&m));
    assert_eq!(got.len(), 1);
    let mut st = ReminderState::default();
    let got = run(&mut st, &cfg, NOON, 60, |m| !(20..25).contains(&m));
    assert!(got.is_empty());
    // 状态可以存取
    let db = Db::open_in_memory().unwrap();
    st.save(db.conn()).unwrap();
    assert_eq!(ReminderState::load(db.conn()).unwrap(), st);
}

#[test]
fn long_gap_between_ticks_counts_as_break() {
    let cfg = Config::default();
    let mut st = ReminderState::default();
    run(&mut st, &cfg, NOON, 45, |_| true);
    // 睡眠 1 小时后回来，重新计时
    let got = run(&mut st, &cfg, NOON + 3600 * 2, 10, |_| true);
    assert!(got.is_empty());
    assert_eq!(st.active_since, Some(NOON + 7200));
}

#[test]
fn eye_care_every_20_minutes_when_enabled() {
    let mut cfg = Config::default();
    cfg.reminders.sedentary.enabled = false;
    cfg.reminders.eye.enabled = true;
    let mut st = ReminderState::default();
    let got = run(&mut st, &cfg, NOON, 60, |_| true);
    assert_eq!(
        got.iter().map(|g| g.0).collect::<Vec<_>>(),
        vec![20, 40, 60]
    );
}

#[test]
fn fixed_zone_controls_day_boundary_and_deferred_reminders() {
    let mut cfg = Config::default();
    cfg.record.utc_offset_minutes = Some(480);
    let now = local(datetime!(2026-12-12 00:40));
    let tz = cfg.record.time_zone();
    assert_eq!(
        daytime::logical_day(now, cfg.day_start(), &tz),
        date!(2026 - 12 - 11)
    );
    let next = daytime::day_range(date!(2026 - 12 - 11), cfg.day_start(), &tz).1;
    assert_eq!(next, local(datetime!(2026-12-12 04:00)));
    let mut st = ReminderState::default();
    let mut game = tick(now, true);
    game.dnd.fullscreen = true;
    assert!(matches!(
        st.tick(&game, &cfg, &tz).as_slice(),
        [Decision::Defer(ReminderKind::LateNight { .. })]
    ));
    cfg.record.utc_offset_minutes = Some(-300);
    let tz = cfg.record.time_zone();
    assert!(st.tick(&tick(now + 60, true), &cfg, &tz).is_empty());
    assert!(st.pending.is_empty());
    assert_eq!(daytime::local_hour(now, &tz), 11);
}

#[test]
fn late_night_once_per_night() {
    let cfg = Config::default();
    let mut st = ReminderState::default();
    let t0 = local(datetime!(2026-12-12 00:00));
    let got = run(&mut st, &cfg, t0, 120, |_| true);
    let late: Vec<i64> = got
        .iter()
        .filter(|g| matches!(g.1, ReminderKind::LateNight { .. }))
        .map(|g| g.0)
        .collect();
    assert_eq!(late, vec![30]);
    // 第二天晚上再提醒一次
    let t1 = local(datetime!(2026-12-13 00:40));
    let d = st.tick(&tick(t1, true), &cfg, &TZ);
    assert!(
        shows(&d)
            .iter()
            .any(|k| matches!(k, ReminderKind::LateNight { .. }))
    );
    // 白天不提醒
    assert!(!in_late_window(12 * 3600, 1800, 4 * 3600));
    assert!(in_late_window(23 * 3600 + 1800, 23 * 3600, 4 * 3600));
    assert!(in_late_window(3600, 23 * 3600, 4 * 3600));
}

#[test]
fn app_limits_80_and_100_once_each() {
    let mut cfg = Config::default();
    cfg.reminders.sedentary.enabled = false;
    cfg.reminders.app_limits.push(AppLimit {
        exe_name: "Game.exe".into(),
        minutes_per_day: 60,
        enabled: true,
    });
    let mut st = ReminderState::default();
    let at = |secs: i64, now: i64, st: &mut ReminderState| {
        let usage = vec![("game.EXE".to_string(), secs)];
        let t = Tick {
            app_usage_today: &usage,
            ..tick(now, true)
        };
        st.tick(&t, &cfg, &TZ)
    };
    assert!(at(40 * 60, NOON, &mut st).is_empty());
    let d = at(48 * 60, NOON + 60, &mut st);
    assert!(matches!(
        shows(&d)[0],
        ReminderKind::AppLimit { percent: 80, .. }
    ));
    assert!(at(50 * 60, NOON + 120, &mut st).is_empty());
    let d = at(60 * 60, NOON + 180, &mut st);
    assert!(matches!(
        shows(&d)[0],
        ReminderKind::AppLimit { percent: 100, .. }
    ));
    assert!(at(70 * 60, NOON + 240, &mut st).is_empty());
    // 第二天重新计算；一下子超过 100% 只提醒一次
    let d = at(90 * 60, NOON + 86_400, &mut st);
    assert_eq!(d.len(), 1);
    assert!(at(95 * 60, NOON + 86_460, &mut st).is_empty());
}

#[test]
fn dnd_defers_then_shows_or_expires() {
    let cfg = Config::default();
    let mut st = ReminderState::default();
    run(&mut st, &cfg, NOON, 49, |_| true);
    let full = |now: i64, fullscreen: bool| Tick {
        dnd: DndInput {
            fullscreen,
            ..Default::default()
        },
        ..tick(now, true)
    };
    let d = st.tick(&full(NOON + 50 * 60, true), &cfg, &TZ);
    assert!(matches!(
        d[0],
        Decision::Defer(ReminderKind::Sedentary { .. })
    ));
    assert_eq!(st.pending.len(), 1);
    // 退出全屏后补弹
    let d = st.tick(&full(NOON + 51 * 60, false), &cfg, &TZ);
    assert!(matches!(
        d[0],
        Decision::Show(ReminderKind::Sedentary { .. })
    ));
    assert!(st.pending.is_empty());
    assert_eq!(st.history.len(), 1);
    // 推迟太久就作废
    let mut st = ReminderState::default();
    run(&mut st, &cfg, NOON, 49, |_| true);
    st.tick(&full(NOON + 50 * 60, true), &cfg, &TZ);
    for m in 51..90 {
        st.tick(&full(NOON + m * 60, true), &cfg, &TZ);
    }
    let d = st.tick(&full(NOON + 90 * 60, false), &cfg, &TZ);
    assert!(
        shows(&d)
            .iter()
            .all(|k| matches!(k, ReminderKind::Sedentary { minutes } if *minutes >= 90))
    );
}

#[test]
fn reminder_copy_is_gentle() {
    let day = date!(2026 - 12 - 11);
    let kinds = [
        ReminderKind::Sedentary { minutes: 50 },
        ReminderKind::EyeCare,
        ReminderKind::LateNight {
            after: ClockTime::new(0, 30).to_string(),
        },
        ReminderKind::AppLimit {
            exe_name: "Game.exe".into(),
            limit_minutes: 60,
            used_minutes: 48,
            percent: 80,
        },
        ReminderKind::AppLimit {
            exe_name: "Game.exe".into(),
            limit_minutes: 60,
            used_minutes: 60,
            percent: 100,
        },
    ];
    for k in &kinds {
        let m = reminder_message(k, day);
        assert!(!m.title.is_empty() && !m.body.is_empty());
        for s in [&m.title, &m.body] {
            assert!(!s.contains('！') && !s.contains('!'), "{s}");
            assert!(!s.contains("必须") && !s.contains("应该"), "{s}");
        }
    }
    assert!(reminder_message(&kinds[3], day).body.contains("12 分钟"));
    assert!(
        reminder_message(&kinds[4], day)
            .title
            .starts_with("Game 到")
    );
}

#[test]
fn rituals_morning_and_wrap_up() {
    let mut db = Db::open_in_memory().unwrap();
    let a = mk_app(&db, "a.exe");
    let cfg = Config::default();
    // 12-13（周日）有使用，但没收工
    write(
        &mut db,
        FlushBatch {
            focus: vec![focus(
                a,
                datetime!(2026-12-13 10:00),
                datetime!(2026-12-13 12:00),
            )],
            ..Default::default()
        },
    );
    // 周一凌晨 3 点解锁：还是周日，早安已经…还没触发过 → 周日的早安
    let d = on_session_event(
        &db,
        SessionEvent::Unlock,
        local(datetime!(2026-12-14 03:00)),
        &cfg,
        &TZ,
    )
    .unwrap();
    assert!(
        matches!(d, Some(Ritual::Morning(MorningCard { day, .. })) if day == date!(2026 - 12 - 13))
    );
    // 周一 8 点：新的一天，带周报入口和昨日回顾
    let now = local(datetime!(2026-12-14 08:00));
    let Some(Ritual::Morning(card)) =
        on_session_event(&db, SessionEvent::Boot, now, &cfg, &TZ).unwrap()
    else {
        panic!("应该触发早安");
    };
    assert_eq!(card.weekly_report, Some(date!(2026 - 12 - 07)));
    assert_eq!(card.recap, Some(date!(2026 - 12 - 13)));
    let msg = morning_message(db.conn(), &card, now, &cfg, &TZ).unwrap();
    assert_eq!(msg.title, "早上好");
    assert!(msg.body.contains("昨天我们一起度过了 2 小时"));
    assert!(msg.body.contains("周报"));
    // 同一天不再触发
    assert_eq!(
        on_session_event(&db, SessionEvent::Unlock, now + 600, &cfg, &TZ).unwrap(),
        None
    );
    // 收工：18:00 之前锁屏不触发，之后第一次触发
    assert_eq!(
        on_session_event(
            &db,
            SessionEvent::Lock,
            local(datetime!(2026-12-14 17:00)),
            &cfg,
            &TZ
        )
        .unwrap(),
        None
    );
    let w = on_session_event(
        &db,
        SessionEvent::Lock,
        local(datetime!(2026-12-14 19:00)),
        &cfg,
        &TZ,
    )
    .unwrap();
    let Some(Ritual::WrapUp(wc)) = w else {
        panic!()
    };
    assert_eq!(wc.day, date!(2026 - 12 - 14));
    assert!(wrap_up_message(db.conn(), &wc, &cfg, &TZ).unwrap().title == "今日回响");
    // 凌晨 1 点锁屏仍属于 12-14，已经收工过
    assert_eq!(
        on_session_event(
            &db,
            SessionEvent::Lock,
            local(datetime!(2026-12-15 01:00)),
            &cfg,
            &TZ
        )
        .unwrap(),
        None
    );
    // 第二天早安：昨天收工了，不补回顾；不是周一，没有周报
    let Some(Ritual::Morning(c2)) = on_session_event(
        &db,
        SessionEvent::Wake,
        local(datetime!(2026-12-15 09:00)),
        &cfg,
        &TZ,
    )
    .unwrap() else {
        panic!()
    };
    assert_eq!((c2.recap, c2.weekly_report), (None, None));
    let log = ritual_log(db.conn(), date!(2026 - 12 - 13), date!(2026 - 12 - 15)).unwrap();
    assert_eq!(log.len(), 4);
    assert!(ritual_done(db.conn(), date!(2026 - 12 - 14), RITUAL_WRAP_UP).unwrap());
    // 关掉早安就不触发
    let mut off = cfg.clone();
    off.rituals.morning = false;
    assert_eq!(
        on_session_event(
            &db,
            SessionEvent::Unlock,
            local(datetime!(2026-12-16 09:00)),
            &off,
            &TZ
        )
        .unwrap(),
        None
    );
}
