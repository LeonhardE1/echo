//! 成就（PRODUCT 2.6）的界面部分：主页底部入口、成就墙（主页的二级页面）、启动时的庆祝卡片。
//!
//! 成就的评估和「待庆祝」列表由 daemon 维护（`echo_core::achievements`）；界面只读数据库，
//! 唯一的写操作是庆祝卡片看完后 `clear_pending_celebrations`（用读写连接，短暂打开即关）。
//! 节日彩蛋（主页问候 + 设置页生日）在 [`festival`]。

pub mod festival;
mod view;

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use echo_core::Db;
use echo_core::achievements::{self, AchievementDef, AchievementStatus};
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::app::AppCtx;
use crate::{
    AchievementBadgeData, AchievementData, AchievementGroupData, AppWindow, HomeData, Page, Router,
};

struct State {
    ui: slint::Weak<AppWindow>,
    ctx: Rc<AppCtx>,
    /// 上一次显示的分组（没变就不重建模型）
    groups: RefCell<Vec<view::Group>>,
    /// 待庆祝的成就（启动时读一次）和当前显示到第几个
    pending: RefCell<Vec<&'static AchievementDef>>,
    pos: Cell<usize>,
}

thread_local! {
    /// 页面状态的唯一强引用。各回调只持有 `Weak`，没有这里的强引用 State 会在 `setup` 返回时被释放，
    /// 「收下啦」、选中徽章、主页入口刷新就全都失效（庆祝卡片关不掉）。
    static STATE: RefCell<Option<Rc<State>>> = const { RefCell::new(None) };
}

use crate::clock::now_unix;

pub fn setup(ui: &AppWindow, ctx: &Rc<AppCtx>) {
    let state = Rc::new(State {
        ui: ui.as_weak(),
        ctx: ctx.clone(),
        groups: RefCell::new(Vec::new()),
        pending: RefCell::new(Vec::new()),
        pos: Cell::new(0),
    });
    STATE.with(|s| *s.borrow_mut() = Some(state.clone()));
    festival::setup(ui, ctx);

    let data = ui.global::<AchievementData>();
    {
        let weak = Rc::downgrade(&state);
        data.on_select(move |id| {
            if let Some(state) = weak.upgrade() {
                state.select(&id);
            }
        });
    }
    {
        let weak = Rc::downgrade(&state);
        data.on_celebrate_accept(move || {
            if let Some(state) = weak.upgrade() {
                state.next_celebration();
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.global::<HomeData>().on_open_achievement(move || {
            if let Some(ui) = weak.upgrade() {
                ui.global::<Router>().invoke_go(Page::Achievements);
            }
        });
    }
    {
        let weak = Rc::downgrade(&state);
        ctx.on_page_shown(move |page| {
            let Some(state) = weak.upgrade() else { return };
            match page {
                Page::Home => state.refresh_entry(),
                Page::Achievements => state.refresh_wall(),
                _ => {}
            }
        });
    }

    state.start_celebrations();
}

impl State {
    fn statuses(&self) -> Option<Vec<AchievementStatus>> {
        self.ctx
            .with_db(|db| achievements::list_with_progress(db.conn()))
            .and_then(|r| {
                r.map_err(|e| echo_core::log_warn!("读取成就失败：{e}"))
                    .ok()
            })
    }

    /// 主页底部入口：最近解锁的，或最接近解锁的进度。
    fn refresh_entry(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let home = ui.global::<HomeData>();
        let entry = self.statuses().and_then(|list| {
            view::home_entry(&list, now_unix(), &self.ctx.config().record.time_zone())
        });
        match entry {
            Some((title, text)) => {
                home.set_achievement_title(title.into());
                home.set_achievement_text(text.into());
                home.set_show_achievement(true);
            }
            None => home.set_show_achievement(false),
        }
    }

    fn refresh_wall(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let data = ui.global::<AchievementData>();
        let Some(list) = self.statuses() else {
            data.set_has_data(false);
            data.set_loading(false);
            return;
        };
        let groups = view::groups(&list, now_unix(), &self.ctx.config().record.time_zone());
        data.set_total_count(list.len() as i32);
        data.set_unlocked_count(list.iter().filter(|s| s.is_unlocked()).count() as i32);
        if *self.groups.borrow() != groups {
            let model: Vec<AchievementGroupData> = groups.iter().map(group_data).collect();
            data.set_groups(ModelRc::from(Rc::new(VecModel::from(model))));
            *self.groups.borrow_mut() = groups;
        }
        // 选中项：保留之前的选择（数据刷新后同步内容），没有就默认选一个
        let current = data.get_selected_id().to_string();
        let id = if current.is_empty() || self.find(&current).is_none() {
            view::default_selection(&list).unwrap_or_default()
        } else {
            current
        };
        self.select(&id);
        data.set_has_data(true);
        data.set_loading(false);
    }

    fn find(&self, id: &str) -> Option<view::Badge> {
        self.groups
            .borrow()
            .iter()
            .flat_map(|g| g.items.iter())
            .find(|b| b.id == id)
            .cloned()
    }

    fn select(&self, id: &str) {
        let Some(ui) = self.ui.upgrade() else { return };
        let data = ui.global::<AchievementData>();
        if let Some(b) = self.find(id) {
            data.set_selected(badge_data(&b));
            data.set_selected_id(id.into());
        }
    }

    /// 启动时：有待庆祝的成就就弹出第一张。
    fn start_celebrations(&self) {
        let pending = self
            .ctx
            .with_db(|db| achievements::pending_celebrations(db.conn()))
            .and_then(Result::ok)
            .unwrap_or_default();
        if pending.is_empty() {
            return;
        }
        echo_core::log_info!("庆祝 {} 个新成就", pending.len());
        *self.pending.borrow_mut() = pending;
        self.pos.set(0);
        self.show_celebration();
    }

    fn show_celebration(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let data = ui.global::<AchievementData>();
        let pending = self.pending.borrow();
        let Some(def) = pending.get(self.pos.get()) else {
            data.set_celebrate_visible(false);
            return;
        };
        data.set_celebrate_name(def.name.into());
        data.set_celebrate_description(def.description.into());
        data.set_celebrate_counter(if pending.len() > 1 {
            format!("{} / {}", self.pos.get() + 1, pending.len()).into()
        } else {
            "".into()
        });
        data.set_celebrate_serial(data.get_celebrate_serial() + 1);
        data.set_celebrate_visible(true);
    }

    /// 「收下啦」：换下一张；全部看完后关闭并清空待庆祝列表。
    fn next_celebration(&self) {
        self.pos.set(self.pos.get() + 1);
        if self.pos.get() < self.pending.borrow().len() {
            self.show_celebration();
            return;
        }
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<AchievementData>().set_celebrate_visible(false);
        }
        self.pending.borrow_mut().clear();
        clear_pending();
        self.refresh_entry();
    }
}

/// 用读写连接清空待庆祝列表（界面平时只读数据库，这是唯一的写入）。
fn clear_pending() {
    let result = echo_core::paths::db_path()
        .map_err(|e| e.to_string())
        .and_then(|p| Db::open(&p).map_err(|e| e.to_string()))
        .and_then(|db| achievements::clear_pending_celebrations(&db).map_err(|e| e.to_string()));
    if let Err(e) = result {
        echo_core::log_warn!("清空待庆祝成就失败：{e}");
    }
}

fn badge_data(b: &view::Badge) -> AchievementBadgeData {
    AchievementBadgeData {
        id: b.id.clone().into(),
        name: b.name.clone().into(),
        description: b.description.clone().into(),
        icon: b.icon,
        unlocked: b.unlocked,
        masked: b.masked,
        progress: b.progress,
        progress_text: b.progress_text.clone().into(),
        unlocked_text: b.unlocked_text.clone().into(),
    }
}

fn group_data(g: &view::Group) -> AchievementGroupData {
    let items: Vec<AchievementBadgeData> = g.items.iter().map(badge_data).collect();
    AchievementGroupData {
        title: g.title.clone().into(),
        caption: g.caption.clone().into(),
        items: ModelRc::from(Rc::new(VecModel::from(items))),
    }
}
