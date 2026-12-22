//! 设置页（DESIGN 11.5）：外观 / 记录 / 隐私与数据 / 通用 / 关于。
//!
//! - 通过 AppCtx 保存设置（写 config.toml 并给 daemon 发 `ReloadConfig`）；
//! - 统计名单改动后，还要用读写连接把 db 里 `app.excluded` 同步成和配置一致；
//! - 暂停 / 恢复 / 状态走 daemon 管道；删除全部数据时先让 daemon 暂停，删完再恢复，避免写入冲突；
//! - 导出、删除放到后台线程，结果用 `slint::invoke_from_event_loop` 交回界面线程。

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use echo_core::Db;
use echo_core::daytime::{self, TimeZone};
use echo_core::import::ImportSummary;
use echo_core::ipc::{PauseFor, Request, Response};
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::app::AppCtx;
use crate::ipc_client::{DEFAULT_TIMEOUT, request};
use crate::{AppWindow, DeveloperData, ListedApp, Page, SettingsData, theme};

/// 离开判定可选的分钟数（与 settings.slint 的 `idle-options` 一致）。
const IDLE_OPTIONS: [u32; 5] = [3, 5, 10, 15, 30];
/// 一天的起点下拉框：0:00–6:00 每半小时一项，共 13 项。
const DAY_START_SLOTS: i32 = 13;

/// 页面状态（只在界面线程使用）。
#[derive(Default)]
struct State {
    /// 最近一次导出的目录（「打开文件夹」用）
    export_dir: RefCell<Option<PathBuf>>,
    /// 只有最近一次请求可以更新状态（切页、手动刷新、暂停/恢复可能相继发生）。
    status_seq: Arc<AtomicU64>,
}

pub fn setup(ui: &AppWindow, ctx: &Rc<AppCtx>) {
    let state = Rc::new(State::default());
    let data = ui.global::<SettingsData>();
    data.set_version(env!("CARGO_PKG_VERSION").into());
    load_from_config(ui, ctx);
    refresh_autostart(ui);
    crate::update::page::setup(ui, ctx);

    setup_developer(ui, ctx, &state);
    setup_appearance(ui, ctx);
    setup_record(ui, ctx);
    setup_privacy(ui, ctx, &state);

    let weak = ui.as_weak();
    data.on_set_autostart(move |on| {
        let Some(ui) = weak.upgrade() else { return };
        if let Err(e) = autostart::set(on) {
            echo_core::log_error!("设置开机启动失败：{e}");
        }
        refresh_autostart(&ui);
    });

    let (weak, c) = (ui.as_weak(), ctx.clone());
    data.on_refresh_section(move |section| {
        let Some(ui) = weak.upgrade() else { return };
        match section {
            1 => refresh_listed(&ui, &c),
            2 => refresh_status(&ui, &c, &state),
            4 if ui.global::<DeveloperData>().get_enabled() => {
                ui.global::<DeveloperData>().invoke_refresh()
            }
            _ => {}
        }
    });

    let weak = ui.as_weak();
    ctx.on_page_shown(move |page| {
        if page == Page::Settings
            && let Some(ui) = weak.upgrade()
        {
            refresh_autostart(&ui);
        }
    });
}

/// 仅按需读取元信息。开发者模式不写 config.toml，也不向 daemon 发送控制指令。
fn setup_developer(ui: &AppWindow, ctx: &Rc<AppCtx>, state: &Rc<State>) {
    let dev = ui.global::<DeveloperData>();
    let build = if cfg!(debug_assertions) {
        "调试版"
    } else {
        "发布版"
    };
    dev.set_build(format!("{build} · {}", std::env::consts::ARCH).into());
    let (weak, c, s) = (ui.as_weak(), ctx.clone(), state.clone());
    dev.on_refresh(move || {
        let Some(ui) = weak.upgrade() else { return };
        let dev = ui.global::<DeveloperData>();
        if !dev.get_enabled() {
            return;
        }
        refresh_status(&ui, &c, &s);
        let database = c.with_db(Db::schema_version);
        let text = match database {
            Some(Ok(version)) => format!("数据库结构 v{version}"),
            Some(Err(_)) => "无法读取数据库版本".to_owned(),
            None => "数据库尚未创建或无法打开".to_owned(),
        };
        dev.set_database(text.into());
        dev.set_folder_error(Default::default());
    });

    let (weak, c) = (ui.as_weak(), ctx.clone());
    let date_label = move |ctx: &AppCtx| {
        const WEEKDAYS: [&str; 7] = ["周一", "周二", "周三", "周四", "周五", "周六", "周日"];
        let d = daytime::logical_day(
            crate::clock::now_unix(),
            ctx.config().day_start(),
            &ctx.config().record.time_zone(),
        );
        format!(
            "{} 月 {} 日 · {}",
            u8::from(d.month()),
            d.day(),
            WEEKDAYS[d.weekday().number_days_from_monday() as usize]
        )
    };
    dev.set_date_label(date_label(ctx).into());
    dev.on_set_date_offset(move |days| {
        let Some(ui) = weak.upgrade() else { return };
        crate::clock::set_offset_days(i64::from(days));
        let dev = ui.global::<DeveloperData>();
        dev.set_date_offset(days);
        dev.set_date_label(date_label(&c).into());
        echo_core::log_info!("开发者模式：模拟今天偏移 {days} 天");
    });

    let weak = ui.as_weak();
    dev.on_open_folder(move |logs| {
        let Some(ui) = weak.upgrade() else { return };
        let dev = ui.global::<DeveloperData>();
        if !dev.get_enabled() {
            return;
        }
        let dir = if logs {
            echo_core::paths::logs_dir()
        } else {
            echo_core::paths::data_dir()
        };
        let message = match dir {
            Ok(path) if path.is_dir() => {
                match std::process::Command::new("explorer.exe").arg(path).spawn() {
                    Ok(_) => "",
                    Err(_) => "无法打开资源管理器",
                }
            }
            _ => "目录不存在或无法访问",
        };
        dev.set_folder_error(message.into());
    });
}

/// 从配置填充外观、记录两组的当前值。
fn load_from_config(ui: &AppWindow, ctx: &AppCtx) {
    let data = ui.global::<SettingsData>();
    let cfg = ctx.config();
    data.set_accent_index(cfg.appearance.accent.index() as i32);
    data.set_theme_index(theme::theme_mode_index(cfg.appearance.theme));
    let r = &cfg.record;
    data.set_allowlist(r.allowlist_enabled);
    let zones = zone_options(r.time_zone().fixed.map(|offset| offset.0 / 60));
    let index = zones
        .iter()
        .position(|m| Some(*m) == r.utc_offset_minutes)
        .map_or(0, |i| i + 1);
    data.set_zone_index(index as i32);
    data.set_day_start_index(day_start_index(r.day_start_hour, r.day_start_minute));
    data.set_day_start_text(format!("{}:{:02}", r.day_start_hour, r.day_start_minute).into());
    data.set_idle_index(idle_index(r.idle_minutes));
    data.set_idle_text(format!("{} 分钟", r.idle_minutes).into());
}

fn setup_appearance(ui: &AppWindow, ctx: &Rc<AppCtx>) {
    let data = ui.global::<SettingsData>();

    let (weak, c) = (ui.as_weak(), ctx.clone());
    data.on_set_accent(move |i| {
        let Some(ui) = weak.upgrade() else { return };
        ui.global::<SettingsData>().set_accent_index(i);
        c.update_config(|cfg| cfg.appearance.accent = theme::accent_from_index(i));
        theme::apply(&ui, &c.config().appearance);
    });

    let (weak, c) = (ui.as_weak(), ctx.clone());
    data.on_set_theme(move |i| {
        let Some(ui) = weak.upgrade() else { return };
        ui.global::<SettingsData>().set_theme_index(i);
        c.update_config(|cfg| cfg.appearance.theme = theme::theme_mode_from_index(i));
        theme::apply(&ui, &c.config().appearance);
    });
}

// ---------------------------------------------------------------- 记录

fn setup_record(ui: &AppWindow, ctx: &Rc<AppCtx>) {
    let data = ui.global::<SettingsData>();

    let zones = zone_options(
        ctx.config()
            .record
            .time_zone()
            .fixed
            .map(|offset| offset.0 / 60),
    );
    let mut labels = vec!["跟随系统".into()];
    labels.extend(zones.iter().map(|&minutes| zone_label(minutes).into()));
    data.set_zone_options(ModelRc::new(VecModel::from(labels)));

    let (weak, c) = (ui.as_weak(), ctx.clone());
    data.on_set_zone(move |i| {
        let Some(ui) = weak.upgrade() else { return };
        let minutes = if i == 0 {
            None
        } else {
            let Some(&m) = zones.get((i - 1) as usize) else {
                return;
            };
            Some(m)
        };
        save_record(&ui, &c, |r| r.utc_offset_minutes = minutes);
    });

    let (weak, c) = (ui.as_weak(), ctx.clone());
    data.on_set_allowlist(move |enabled| {
        let Some(ui) = weak.upgrade() else { return };
        save_record(&ui, &c, |r| r.allowlist_enabled = enabled);
    });

    let (weak, c) = (ui.as_weak(), ctx.clone());
    data.on_set_day_start(move |i| {
        let Some(ui) = weak.upgrade() else { return };
        let Some((h, m)) = day_start_from_index(i) else {
            return;
        };
        save_record(&ui, &c, |r| {
            r.day_start_hour = h;
            r.day_start_minute = m;
        });
    });

    let (weak, c) = (ui.as_weak(), ctx.clone());
    data.on_set_idle(move |i| {
        let Some(ui) = weak.upgrade() else { return };
        let Some(&minutes) = usize::try_from(i).ok().and_then(|i| IDLE_OPTIONS.get(i)) else {
            return;
        };
        save_record(&ui, &c, |r| r.idle_minutes = minutes);
    });

    let (weak, c) = (ui.as_weak(), ctx.clone());
    data.on_add_listed(move |exe| {
        let Some(ui) = weak.upgrade() else { return };
        let exe = exe.trim().to_string();
        if exe.is_empty() || c.config().record.is_listed(&exe) {
            return;
        }
        save_record(&ui, &c, |r| r.app_list_mut().push(exe));
    });

    let (weak, c) = (ui.as_weak(), ctx.clone());
    data.on_remove_listed(move |exe| {
        let Some(ui) = weak.upgrade() else { return };
        save_record(&ui, &c, |r| {
            r.app_list_mut()
                .retain(|e| !e.trim().eq_ignore_ascii_case(exe.trim()));
        });
    });
}

fn save_record(ui: &AppWindow, ctx: &AppCtx, edit: impl FnOnce(&mut echo_core::config::Record)) {
    let old = ctx.config().record.clone();
    let saved = ctx.update_record(edit);
    ui.global::<SettingsData>().set_record_failed(!saved);
    load_from_config(ui, ctx);
    let cfg = ctx.config();
    if !old.same_app_filter(&cfg.record) {
        sync_excluded_db(ctx);
        refresh_listed(ui, ctx);
    }
}

/// 整点和常用的非整点 UTC 偏移。也保留配置文件中手动指定的分钟数。
fn zone_options(current: Option<i32>) -> Vec<i32> {
    let mut zones: Vec<_> = (-12..=14).map(|hour| hour * 60).collect();
    zones.extend([
        -570, -210, -150, 210, 270, 330, 345, 390, 525, 570, 630, 765, 825,
    ]);
    // 北京时间紧随「跟随系统」，其余按 UTC 偏移排列。
    zones.sort_unstable_by_key(|&m| (m != 480, m));
    // 手动配置的特殊偏移排在末尾，切换后其他选项的序号仍然稳定。
    if let Some(m) = current
        && !zones.contains(&m)
    {
        zones.push(m);
    }
    zones
}

fn zone_label(minutes: i32) -> String {
    let sign = if minutes < 0 { '-' } else { '+' };
    let m = minutes.abs();
    let city = if minutes == 480 { " 北京" } else { "" };
    format!("UTC{sign}{:02}:{:02}{city}", m / 60, m % 60)
}

/// 下拉框序号（0:00 起每半小时一项）；不在列表里的值返回 -1。
fn day_start_index(hour: u8, minute: u8) -> i32 {
    let mins = i32::from(hour) * 60 + i32::from(minute);
    if mins % 30 == 0 && mins / 30 < DAY_START_SLOTS {
        mins / 30
    } else {
        -1
    }
}

fn day_start_from_index(i: i32) -> Option<(u8, u8)> {
    (0..DAY_START_SLOTS)
        .contains(&i)
        .then_some(((i / 2) as u8, if i % 2 == 1 { 30 } else { 0 }))
}

fn idle_index(minutes: u32) -> i32 {
    IDLE_OPTIONS
        .iter()
        .position(|&m| m == minutes)
        .map_or(-1, |i| i as i32)
}

/// 把配置里的统计名单（exe 名）配上数据库里的显示名，推给界面。
fn refresh_listed(ui: &AppWindow, ctx: &AppCtx) {
    if ctx.config().record.app_list().is_empty() {
        ui.global::<SettingsData>().set_listed(ModelRc::default());
        return;
    }
    let apps = ctx
        .with_db(|db| db.apps().unwrap_or_default())
        .unwrap_or_default();
    let items: Vec<ListedApp> = ctx
        .config()
        .record
        .app_list()
        .iter()
        .map(|exe| {
            let label = apps
                .iter()
                .find(|a| a.exe_name.eq_ignore_ascii_case(exe.trim()))
                .map_or_else(
                    || exe.trim_end_matches(".exe").to_string(),
                    |a| a.label().to_string(),
                );
            ListedApp {
                exe: exe.as_str().into(),
                label: label.into(),
            }
        })
        .collect();
    ui.global::<SettingsData>()
        .set_listed(ModelRc::new(VecModel::from(items)));
}

/// 用读写连接让 `app.excluded` 与配置一致。数据库还不存在时什么也不做（不能替 daemon 建库）。
fn sync_excluded_db(ctx: &AppCtx) {
    let Ok(path) = echo_core::paths::db_path() else {
        return;
    };
    if !path.exists() {
        return;
    }
    let record = ctx.config().record.clone();
    match Db::open(&path).and_then(|db| echo_core::export::sync_excluded(db.conn(), &record)) {
        Ok(n) => echo_core::log_info!("统计名单已同步到数据库（{n} 个应用）"),
        Err(e) => echo_core::log_error!("同步统计名单失败：{e}"),
    }
}

// ---------------------------------------------------------------- 隐私与数据

fn setup_privacy(ui: &AppWindow, ctx: &Rc<AppCtx>, state: &Rc<State>) {
    let data = ui.global::<SettingsData>();

    let (weak, c, s) = (ui.as_weak(), ctx.clone(), state.clone());
    data.on_pause(move |kind| {
        let Some(ui) = weak.upgrade() else { return };
        let duration = match kind {
            0 => PauseFor::Minutes(30),
            1 => PauseFor::Minutes(60),
            _ => PauseFor::UntilTomorrow,
        };
        c.pipe.enqueue(move |pipe| {
            if let Err(e) = request(pipe, &Request::Pause { duration }, DEFAULT_TIMEOUT) {
                echo_core::log_warn!("暂停记录失败：{e}");
            }
        });
        refresh_status(&ui, &c, &s);
    });

    let (weak, c, s) = (ui.as_weak(), ctx.clone(), state.clone());
    data.on_resume(move || {
        let Some(ui) = weak.upgrade() else { return };
        c.pipe.enqueue(move |pipe| {
            if let Err(e) = request(pipe, &Request::Resume, DEFAULT_TIMEOUT) {
                echo_core::log_warn!("恢复记录失败：{e}");
            }
        });
        refresh_status(&ui, &c, &s);
    });

    let (weak, c, s) = (ui.as_weak(), ctx.clone(), state.clone());
    data.on_export(move |json| {
        if let Some(ui) = weak.upgrade() {
            start_export(&ui, &s, json, &c.config().record.time_zone());
        }
    });

    let s = state.clone();
    data.on_open_export_dir(move || {
        if let Some(dir) = s.export_dir.borrow().as_ref() {
            let _ = std::process::Command::new("explorer.exe").arg(dir).spawn();
        }
    });

    let (weak, c) = (ui.as_weak(), ctx.clone());
    data.on_import_json(move || {
        if let Some(ui) = weak.upgrade() {
            start_import(&ui, &c);
        }
    });

    let (weak, c) = (ui.as_weak(), ctx.clone());
    data.on_delete_all(move || {
        if let Some(ui) = weak.upgrade() {
            start_delete(&ui, &c);
        }
    });
}

/// 管道繁忙时可能等待 200ms，不在切页回调中等待。
fn refresh_status(ui: &AppWindow, ctx: &AppCtx, state: &State) {
    let weak = ui.as_weak();
    let tz = ctx.config().record.time_zone();
    let latest = state.status_seq.clone();
    let seq = latest.fetch_add(1, Ordering::Relaxed) + 1;
    ctx.pipe.enqueue(move |pipe| {
        if seq != latest.load(Ordering::Relaxed) {
            return;
        }
        let result = request(pipe, &Request::Status, DEFAULT_TIMEOUT);
        let _ = weak.upgrade_in_event_loop(move |ui| {
            if seq == latest.load(Ordering::Relaxed) {
                apply_status(&ui, result, &tz);
            }
        });
    });
}

fn apply_status(ui: &AppWindow, result: std::io::Result<Response>, tz: &dyn TimeZone) {
    let data = ui.global::<SettingsData>();
    match result {
        Ok(Response::Status(s)) => {
            data.set_daemon_running(true);
            data.set_paused(s.paused_until.is_some());
            data.set_pause_status(pause_status_text(s.paused_until, s.now, tz).into());
        }
        _ => {
            data.set_daemon_running(false);
            data.set_paused(false);
            data.set_pause_status("后台记录程序没有运行".into());
        }
    }
}

/// 「已暂停，18:30 恢复」/「已暂停，明天 4:00 恢复」/「正在记录」。
fn pause_status_text(paused_until: Option<i64>, now: i64, tz: &dyn TimeZone) -> String {
    let Some(until) = paused_until else {
        return "正在记录".into();
    };
    let secs = daytime::local_secs_of_day(until, tz);
    let day = if daytime::local_date(until, tz) == daytime::local_date(now, tz) {
        ""
    } else {
        "明天 "
    };
    format!("已暂停，{day}{}:{:02} 恢复", secs / 3600, secs % 3600 / 60)
}

fn now_unix() -> i64 {
    // 导出目录名、暂停倒计时按真实时间走，不受「模拟今天」影响
    crate::clock::real_now()
}

/// 选目录 → 后台线程导出到 `<目录>\Echo 导出 YYYY-MM-DD` → 回到界面线程显示结果。
fn start_export(ui: &AppWindow, state: &State, json: bool, tz: &dyn TimeZone) {
    let data = ui.global::<SettingsData>();
    let Some(base) = folder_picker::pick(crate::window::hwnd(), "选择导出位置") else {
        return;
    };
    let Ok(db_path) = echo_core::paths::db_path() else {
        return;
    };
    if !db_path.exists() {
        data.set_export_failed(false);
        data.set_export_done(false);
        data.set_export_message("还没有可以导出的数据".into());
        return;
    }
    let now = now_unix();
    let dir = base.join(format!(
        "Echo 导出 {}",
        daytime::day_key(daytime::local_date(now, tz))
    ));
    *state.export_dir.borrow_mut() = Some(dir.clone());
    data.set_exporting(true);
    data.set_export_done(false);
    data.set_export_failed(false);
    data.set_export_message("正在导出…".into());

    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let result = export_to(&db_path, &dir, json, now);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            let data = ui.global::<SettingsData>();
            data.set_exporting(false);
            match result {
                Ok(()) => {
                    data.set_export_done(true);
                    data.set_export_message(format!("已导出到 {}", dir.display()).into());
                }
                Err(e) => {
                    echo_core::log_error!("导出失败：{e}");
                    data.set_export_failed(true);
                    data.set_export_message(format!("导出失败：{e}").into());
                }
            }
        });
    });
}

fn export_to(db_path: &Path, dir: &Path, json: bool, now: i64) -> Result<(), String> {
    let db = Db::open_readonly(db_path).map_err(|e| e.to_string())?;
    let result = if json {
        echo_core::export::export_json(db.conn(), dir, now).map(|_| ())
    } else {
        echo_core::export::export_csv(db.conn(), dir).map(|_| ())
    };
    result.map_err(|e| e.to_string())
}

/// 选 `echo-export.json` → 后台线程里「daemon 暂停 → 合并导入 → 恢复原来的暂停状态」→ 回到界面线程显示结果。
fn start_import(ui: &AppWindow, ctx: &Rc<AppCtx>) {
    let data = ui.global::<SettingsData>();
    if data.get_importing() || data.get_exporting() || data.get_deleting() {
        return;
    }
    let Some(path) = crate::file_dialog::choose_json(crate::window::hwnd()) else {
        return;
    };
    data.set_importing(true);
    data.set_import_failed(false);
    data.set_import_message("正在导入…".into());
    let weak = ui.as_weak();
    ctx.pipe.enqueue(move |pipe| {
        let result = import_from_file(pipe, &path);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            let data = ui.global::<SettingsData>();
            data.set_importing(false);
            match result {
                Ok(summary) => {
                    data.set_import_failed(false);
                    data.set_import_message(import_message(&summary).into());
                }
                Err(e) => {
                    echo_core::log_error!("导出 JSON 导入失败：{e}");
                    data.set_import_failed(true);
                    data.set_import_message(format!("导入失败：{e}").into());
                }
            }
        });
    });
}

fn import_message(summary: &ImportSummary) -> String {
    let total = summary.apps_added
        + summary.apps_matched
        + summary.focus_spans
        + summary.presence_spans
        + summary.input_minutes
        + summary.key_hours
        + summary.shortcuts
        + summary.sys_events
        + summary.achievements
        + summary.rituals
        + summary.notifications;
    if total == 0 {
        return "文件里没有可合并的数据".into();
    }
    format!(
        "已合并导入：应用 +{}（匹配 {}），屏幕区间 {} 条，键鼠 {} 条，按键小时 {} 条，快捷键 {} 条，通知 {} 条",
        summary.apps_added,
        summary.apps_matched,
        summary.focus_spans,
        summary.input_minutes,
        summary.key_hours,
        summary.shortcuts,
        summary.notifications
    )
}

fn import_from_file(pipe: &str, path: &Path) -> Result<ImportSummary, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("读取文件失败：{e}"))?;
    let send = |req: Request| {
        if let Err(e) = request(pipe, &req, DEFAULT_TIMEOUT) {
            echo_core::log_warn!("通知 daemon 失败（{req:?}）：{e}");
        }
    };
    // None：daemon 没运行；Some(x)：原来的暂停状态。先暂停（会先把内存数据落盘），导入后再恢复。
    let before = match request(pipe, &Request::Status, DEFAULT_TIMEOUT) {
        Ok(Response::Status(s)) => Some(s.paused_until),
        _ => None,
    };
    if before.is_some() {
        send(Request::Pause {
            duration: PauseFor::Minutes(10),
        });
    }
    let result = (|| {
        let db_path = echo_core::paths::db_path().map_err(|e| e.to_string())?;
        let db = Db::open(&db_path).map_err(|e| e.to_string())?;
        echo_core::import::import_json_str(db.conn(), &text).map_err(|e| e.to_string())
    })();
    match before {
        Some(None) => send(Request::Resume),
        Some(Some(until)) => {
            // 原来就在暂停：按剩余时间重新暂停
            let left = (until - now_unix()).max(60);
            send(Request::Pause {
                duration: PauseFor::Minutes(((left + 59) / 60) as u32),
            });
        }
        None => {}
    }
    result
}

/// 删除全部数据：后台线程里「daemon 暂停 → 删除 → 恢复原来的状态」。
fn start_delete(ui: &AppWindow, ctx: &AppCtx) {
    let data = ui.global::<SettingsData>();
    if data.get_deleting() {
        return;
    }
    data.set_deleting(true);
    let weak = ui.as_weak();
    ctx.pipe.enqueue(move |pipe| {
        let result = delete_everything(pipe);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            let data = ui.global::<SettingsData>();
            data.set_deleting(false);
            data.set_confirm_delete(false);
            match result {
                Ok(()) => {
                    data.set_delete_failed(false);
                    data.set_delete_message("已删除全部数据".into());
                }
                Err(e) => {
                    echo_core::log_error!("删除全部数据失败：{e}");
                    data.set_delete_failed(true);
                    data.set_delete_message(format!("删除失败：{e}").into());
                }
            }
        });
    });
}

fn delete_everything(pipe: &str) -> Result<(), String> {
    let send = |req: Request| {
        if let Err(e) = request(pipe, &req, DEFAULT_TIMEOUT) {
            echo_core::log_warn!("通知 daemon 失败（{req:?}）：{e}");
        }
    };
    // None：daemon 没运行；Some(x)：原来的暂停状态
    let before = match request(pipe, &Request::Status, DEFAULT_TIMEOUT) {
        Ok(Response::Status(s)) => Some(s.paused_until),
        _ => None,
    };
    if before.is_some() {
        // 暂停时 daemon 会先把内存里的数据落盘，之后不再写入
        send(Request::Pause {
            duration: PauseFor::Minutes(10),
        });
    }
    let path = echo_core::paths::db_path().map_err(|e| e.to_string())?;
    let result = if path.exists() {
        Db::open(&path)
            .and_then(|db| echo_core::export::delete_all_data(&db))
            .map_err(|e| e.to_string())
    } else {
        Ok(())
    };
    match before {
        Some(None) => send(Request::Resume),
        Some(Some(until)) => {
            // 原来就在暂停：按剩余时间重新暂停
            let left = (until - now_unix()).max(60);
            send(Request::Pause {
                duration: PauseFor::Minutes(((left + 59) / 60) as u32),
            });
        }
        None => {}
    }
    result
}

fn refresh_autostart(ui: &AppWindow) {
    let data = ui.global::<SettingsData>();
    data.set_autostart_available(autostart::daemon_path().is_some_and(|p| p.exists()));
    data.set_autostart(autostart::is_enabled());
}

// ---------------------------------------------------------------- 通用：开机启动

/// 开机启动：`HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 下的值 `Echo`，
/// 值为带引号的 `EchoDaemon.exe` 完整路径（与安装脚本写入的格式一致）。
mod autostart {
    use std::io;
    use std::path::PathBuf;

    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
    };

    use crate::window::wide;

    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const VALUE_NAME: &str = "Echo";
    const ERROR_FILE_NOT_FOUND: u32 = 2;

    /// 与 Echo.exe 同目录的 EchoDaemon.exe。
    pub fn daemon_path() -> Option<PathBuf> {
        let exe = std::env::current_exe().ok()?;
        Some(exe.parent()?.join("EchoDaemon.exe"))
    }

    pub fn is_enabled() -> bool {
        let (key, name) = (wide(RUN_KEY), wide(VALUE_NAME));
        let mut size: u32 = 0;
        // SAFETY: 只查询是否存在和大小，不传缓冲区
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                name.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut size,
            )
        };
        status == 0
    }

    pub fn set(on: bool) -> io::Result<()> {
        let (key, name) = (wide(RUN_KEY), wide(VALUE_NAME));
        let status = if on {
            let path = daemon_path().filter(|p| p.exists()).ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "没有找到 EchoDaemon.exe")
            })?;
            let value = wide(&format!("\"{}\"", path.display()));
            let bytes = u32::try_from(value.len() * 2).map_err(io::Error::other)?;
            // SAFETY: value 是以 0 结尾的 UTF-16，bytes 含结尾的 0
            unsafe {
                RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    key.as_ptr(),
                    name.as_ptr(),
                    REG_SZ,
                    value.as_ptr().cast(),
                    bytes,
                )
            }
        } else {
            // SAFETY: 字符串都以 0 结尾
            let s = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr()) };
            if s == ERROR_FILE_NOT_FOUND { 0 } else { s }
        };
        if status == 0 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(status as i32))
        }
    }
}

// ---------------------------------------------------------------- 选择文件夹

/// 系统的「浏览文件夹」对话框（`SHBrowseForFolderW`，新样式，可新建文件夹）。取消返回 `None`。
mod folder_picker {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;

    use std::ffi::c_void;

    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
    };

    // windows-sys 里这几个声明需要 `Win32_UI_Shell_Common` feature，这里直接声明（布局同 shlobj_core.h）。
    #[repr(C)]
    struct BrowseInfoW {
        hwnd_owner: HWND,
        pidl_root: *const c_void,
        display_name: *mut u16,
        title: *const u16,
        flags: u32,
        callback: *const c_void,
        lparam: isize,
        image: i32,
    }

    const BIF_RETURNONLYFSDIRS: u32 = 0x0001;
    const BIF_NEWDIALOGSTYLE: u32 = 0x0040;
    const GPFIDL_DEFAULT: i32 = 0;

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHBrowseForFolderW(lpbi: *const BrowseInfoW) -> *mut c_void;
        fn SHGetPathFromIDListEx(pidl: *const c_void, path: *mut u16, cch: u32, opts: i32) -> i32;
    }

    use crate::window::wide;

    /// 支持长路径
    const PATH_CAP: usize = 32_768;

    pub fn pick(owner: Option<HWND>, title: &str) -> Option<PathBuf> {
        // SAFETY: 界面线程是 STA（winit 已初始化 OLE 时返回 S_FALSE，同样需要配对 Uninitialize）
        let hr = unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) };
        let com = hr >= 0;
        let title = wide(title);
        let mut display = vec![0u16; 260];
        let info = BrowseInfoW {
            hwnd_owner: owner.unwrap_or(std::ptr::null_mut()),
            pidl_root: std::ptr::null(),
            display_name: display.as_mut_ptr(),
            title: title.as_ptr(),
            flags: BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE,
            callback: std::ptr::null(),
            lparam: 0,
            image: 0,
        };
        // SAFETY: info 里的缓冲区在调用期间有效
        let pidl = unsafe { SHBrowseForFolderW(&info) };
        let result = if pidl.is_null() {
            None
        } else {
            let mut buf = vec![0u16; PATH_CAP];
            // SAFETY: buf 长度已告知；pidl 由系统分配，用 CoTaskMemFree 释放
            let ok = unsafe {
                let ok =
                    SHGetPathFromIDListEx(pidl, buf.as_mut_ptr(), PATH_CAP as u32, GPFIDL_DEFAULT);
                CoTaskMemFree(pidl.cast_const());
                ok
            };
            let len = buf.iter().position(|&c| c == 0).unwrap_or(0);
            (ok != 0 && len > 0).then(|| PathBuf::from(OsString::from_wide(&buf[..len])))
        };
        if com {
            // SAFETY: 与上面成功的 CoInitializeEx 配对
            unsafe { CoUninitialize() };
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use echo_core::daytime::FixedOffset;

    use super::*;

    #[test]
    fn day_start_roundtrip() {
        for i in 0..DAY_START_SLOTS {
            let (h, m) = day_start_from_index(i).unwrap();
            assert_eq!(day_start_index(h, m), i);
        }
        assert_eq!(day_start_index(4, 0), 8);
        assert_eq!(day_start_index(4, 15), -1);
        assert_eq!(day_start_index(7, 0), -1);
        assert_eq!(day_start_from_index(-1), None);
        assert_eq!(day_start_from_index(13), None);
    }

    #[test]
    fn time_zone_choices() {
        let zones = zone_options(Some(345));
        assert_eq!(zones[0], 480);
        assert_eq!(zones.iter().filter(|&&m| m == 345).count(), 1);
        assert_eq!(zone_label(-210), "UTC-03:30");
        assert_eq!(zone_label(345), "UTC+05:45");
        assert_eq!(zone_label(0), "UTC+00:00");
    }

    #[test]
    fn idle_options() {
        assert_eq!(idle_index(5), 1);
        assert_eq!(idle_index(7), -1);
    }

    #[test]
    fn pause_text() {
        let tz = FixedOffset(8 * 3600);
        // 2026-01-01 10:00 (UTC+8)
        let now = 1_767_232_800;
        assert_eq!(pause_status_text(None, now, &tz), "正在记录");
        assert_eq!(
            pause_status_text(Some(now + 30 * 60), now, &tz),
            "已暂停，10:30 恢复"
        );
        assert_eq!(
            pause_status_text(Some(now + 18 * 3600), now, &tz),
            "已暂停，明天 4:00 恢复"
        );
    }
}
