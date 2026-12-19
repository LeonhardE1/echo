//! 应用统计名单和应用额度的共用选择器。按最近使用时间排序需要聚合历史记录，在后台完成。
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use echo_core::Db;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::app::AppCtx;
use crate::{AppChoice, AppPickerData, AppWindow};

struct Candidate {
    id: i64,
    exe: String,
    label: String,
}

impl From<Candidate> for AppChoice {
    fn from(c: Candidate) -> Self {
        Self {
            id: c.id as i32,
            search_key: format!("{}\n{}", c.label, c.exe).to_lowercase().into(),
            initial: initial(&c.label).into(),
            label: c.label.into(),
            exe: c.exe.into(),
        }
    }
}

pub fn setup(ui: &AppWindow, ctx: &Rc<AppCtx>) {
    let picker = ui.global::<AppPickerData>();
    let settings = ctx.clone();
    picker.on_filter(move |all, query, manual| {
        let can_add = manual && !settings.config().record.is_listed(&query);
        filter(all, query, can_add)
    });
    let (weak, ctx) = (ui.as_weak(), ctx.clone());
    let latest = Arc::new(AtomicU64::new(0));
    picker.on_load(move |for_limits| {
        let Some(ui) = weak.upgrade() else { return };
        let data = ui.global::<AppPickerData>();
        data.set_all(ModelRc::default());
        data.set_empty_text("正在读取应用…".into());
        let cfg = ctx.config().clone();
        let weak = weak.clone();
        let latest = latest.clone();
        let seq = latest.fetch_add(1, Ordering::Relaxed) + 1;
        let spawned = std::thread::Builder::new()
            .name("app-picker".into())
            .spawn(move || {
                let mut list = echo_core::paths::db_path()
                    .ok()
                    .and_then(|path| Db::open_readonly(&path).ok())
                    .map(|db| load_candidates(&db))
                    .unwrap_or_default();
                let empty = if list.is_empty() {
                    "还没有记录到任何应用"
                } else {
                    "没有找到应用"
                };
                list.retain(|c| {
                    if for_limits {
                        !super::notifications::has_limit(&cfg, &c.exe)
                    } else {
                        !cfg.record.is_listed(&c.exe)
                    }
                });
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    // 弹窗可能已关闭并在另一个页面重新打开。
                    if latest.load(Ordering::Relaxed) != seq {
                        return;
                    }
                    let data = ui.global::<AppPickerData>();
                    data.set_empty_text(empty.into());
                    data.set_all(ModelRc::new(VecModel::from(
                        list.into_iter().map(AppChoice::from).collect::<Vec<_>>(),
                    )));
                });
            });
        if let Err(e) = spawned {
            echo_core::log_warn!("读取应用列表失败：{e}");
            data.set_empty_text("无法读取应用列表".into());
        }
    });
}

fn filter(all: ModelRc<AppChoice>, query: SharedString, manual: bool) -> ModelRc<AppChoice> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return all;
    }
    let mut matches: Vec<_> = all
        .iter()
        .filter(|row| row.search_key.contains(&q))
        .collect();
    // 白名单启用后，未记录过的应用不会出现在数据库中。
    let exe = query.trim();
    if manual
        && q.ends_with(".exe")
        && q.len() > 4
        && !exe.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|'])
        && !matches.iter().any(|row| row.exe.eq_ignore_ascii_case(exe))
    {
        matches.insert(
            0,
            AppChoice::from(Candidate {
                id: 0,
                exe: exe.to_owned(),
                label: "按文件名添加".into(),
            }),
        );
    }
    ModelRc::new(VecModel::from(matches))
}

/// 应用名首字（色块里显示）。
fn initial(label: &str) -> String {
    label
        .chars()
        .find(|c| !c.is_whitespace())
        .map_or_else(|| "?".into(), |c| c.to_uppercase().collect())
}

/// 数据库里的全部应用，最近使用的排在前面（从没有前台记录的按首次出现时间）。
fn load_candidates(db: &Db) -> Vec<Candidate> {
    let apps = match db.apps() {
        Ok(apps) => apps,
        Err(e) => {
            echo_core::log_warn!("读取应用列表失败：{e}");
            return Vec::new();
        }
    };
    let last_used: std::collections::HashMap<i64, i64> = db
        .conn()
        .prepare("SELECT app_id, MAX(end_ts) FROM focus_span GROUP BY app_id")
        .and_then(|mut stmt| {
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect()
        })
        .unwrap_or_default();
    let mut list: Vec<(i64, Candidate)> = apps
        .iter()
        .map(|a| {
            let recent = last_used.get(&a.id).copied().unwrap_or(a.first_seen);
            let c = Candidate {
                id: a.id,
                exe: a.exe_name.clone(),
                label: a.label().to_string(),
            };
            (recent, c)
        })
        .collect();
    list.sort_by(|a, b| b.0.cmp(&a.0));
    // 同名 exe（不同路径）只留最近的一个
    let mut seen = std::collections::HashSet::new();
    list.into_iter()
        .map(|(_, c)| c)
        .filter(|c| seen.insert(c.exe.to_lowercase()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initials() {
        assert_eq!(initial("chrome"), "C");
        assert_eq!(initial("  微信"), "微");
        assert_eq!(initial(""), "?");
    }

    #[test]
    fn allowlist_can_start_with_an_empty_database() {
        let rows = filter(ModelRc::default(), "  Code.EXE ".into(), true);
        assert_eq!(rows.row_data(0).unwrap().exe, "Code.EXE");
        for q in ["Code", ".exe", r"C:\app.exe", "bad*.exe"] {
            assert_eq!(filter(ModelRc::default(), q.into(), true).row_count(), 0);
        }
        assert_eq!(
            filter(ModelRc::default(), "code.exe".into(), false).row_count(),
            0
        );
    }

    #[test]
    fn query_matches_label_or_exe() {
        let list = VecModel::from_slice(&[AppChoice::from(Candidate {
            id: 1,
            exe: "KeePass.exe".into(),
            label: "KeePass Password Safe".into(),
        })]);
        for query in ["", "  KEEPASS.EXE ", "password"] {
            assert_eq!(filter(list.clone(), query.into(), false).row_count(), 1);
        }
        assert_eq!(filter(list, "chrome".into(), false).row_count(), 0);
    }
}
