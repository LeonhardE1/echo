//! 键盘统计页（DESIGN.md 11.3）：总按键数、ANSI 键盘热力图、快捷键排行、24 小时敲击分布、鼠标分区。
//!
//! 数据流：进入页面、切换期间时，向后台线程（[`data::Worker`]）发一次刷新；它查只读数据库、
//! 合并 daemon 未落盘的增量，整理成 [`view::KeyboardView`]，再用 `slint::invoke_from_event_loop`
//! 交回界面线程写入 `KeyboardData`。隐私：只有「键码 × 小时」的计数，没有内容和顺序。

mod data;
mod layout;
mod view;
#[cfg(test)]
mod view_tests;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::mpsc;

use echo_core::convert;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use super::sync_model;
use crate::app::AppCtx;
use crate::{AppWindow, KeyboardData, KeyboardHour, KeyboardKey, KeyboardShortcut, Page};
use view::Period;

struct KeyboardState {
    ui: slint::Weak<AppWindow>,
    ctx: Rc<AppCtx>,
    tx: RefCell<Option<mpsc::Sender<data::Job>>>,
    generation: Cell<u64>,
    /// 有一次刷新还没回来时为 true；期间又有新请求就记在 `pending`，回来后再发
    busy: Cell<bool>,
    pending: Cell<bool>,
    keys: Rc<VecModel<KeyboardKey>>,
    shortcuts: Rc<VecModel<KeyboardShortcut>>,
    hours: Rc<VecModel<KeyboardHour>>,
}

thread_local! {
    /// 后台线程的结果回到界面线程后，在这里找到页面状态。
    static STATE: RefCell<Option<Rc<KeyboardState>>> = const { RefCell::new(None) };
}

pub fn setup(ui: &AppWindow, ctx: &Rc<AppCtx>) {
    let state = Rc::new(KeyboardState {
        ui: ui.as_weak(),
        ctx: ctx.clone(),
        tx: RefCell::new(None),
        generation: Cell::new(0),
        busy: Cell::new(false),
        pending: Cell::new(false),
        keys: Rc::new(VecModel::default()),
        shortcuts: Rc::new(VecModel::default()),
        hours: Rc::new(VecModel::default()),
    });
    STATE.with(|s| *s.borrow_mut() = Some(state.clone()));

    let d = ui.global::<KeyboardData>();
    d.set_keys(ModelRc::from(state.keys.clone()));
    d.set_shortcuts(ModelRc::from(state.shortcuts.clone()));
    d.set_hours(ModelRc::from(state.hours.clone()));

    {
        let weak = Rc::downgrade(&state);
        d.on_period_changed(move |_| {
            if let Some(state) = weak.upgrade() {
                state.refresh();
            }
        });
    }

    let weak = Rc::downgrade(&state);
    ctx.on_page_shown(move |page| {
        if page == Page::Keyboard
            && let Some(state) = weak.upgrade()
        {
            state.refresh();
        }
    });
}

impl KeyboardState {
    fn period(&self) -> Period {
        self.ui.upgrade().map_or(Period::Today, |ui| {
            Period::from_index(ui.global::<KeyboardData>().get_period())
        })
    }

    fn refresh(&self) {
        if self.busy.get() {
            self.pending.set(true);
            return;
        }
        let job = data::Job {
            period: self.period(),
            day_start: self.ctx.config().day_start(),
            tz: self.ctx.config().record.time_zone(),
            pipe_name: self.ctx.pipe.name().to_string(),
        };
        let mut tx = self.tx.borrow_mut();
        let sender = tx.get_or_insert_with(|| spawn_worker(self.generation.get()));
        if sender.send(job).is_err() {
            // 后台线程意外退出：下次重新起一个
            *tx = None;
            return;
        }
        self.busy.set(true);
    }

    fn apply(&self, out: data::Output) {
        self.busy.set(false);
        if self.pending.replace(false) || out.period != self.period() {
            // 查询期间用户又切换了期间：丢掉旧结果，按当前期间重查
            self.refresh();
            return;
        }
        let Some(ui) = self.ui.upgrade() else { return };
        let v = out.view;
        let d = ui.global::<KeyboardData>();
        d.set_has_data(v.has_data);
        d.set_range_label(v.range_label.into());
        d.set_total_keys(v.total_keys as f32);
        d.set_keys_line(v.keys_line.into());
        d.set_top_key(v.top_key.into());
        d.set_peak_hour(v.peak_hour.into());

        let m = &v.mouse;
        d.set_clicks(m.clicks as f32);
        d.set_clicks_detail(
            format!(
                "左键 {} · 右键 {} · 中键 {}",
                convert::format_count(m.lclick),
                convert::format_count(m.rclick),
                convert::format_count(m.mclick)
            )
            .into(),
        );
        d.set_clicks_line(m.clicks_line.clone().into());
        d.set_scroll(m.scroll as f32);
        d.set_scroll_line(m.scroll_line.clone().into());
        d.set_distance(m.distance);
        d.set_distance_decimals(m.distance_decimals);
        d.set_distance_unit(m.distance_unit.into());
        d.set_distance_line(m.distance_line.clone().into());

        sync_model(
            &self.keys,
            v.keys
                .into_iter()
                .map(|k| KeyboardKey {
                    x: k.x,
                    y: k.y,
                    w: k.w,
                    h: k.h,
                    label: k.label.into(),
                    level: k.level,
                    tip: k.tip.into(),
                    numpad: k.numpad,
                })
                .collect(),
        );
        sync_model(
            &self.shortcuts,
            v.shortcuts
                .into_iter()
                .enumerate()
                .map(|(i, s)| {
                    // 嵌套的 ModelRc 按身份判等；组合键没变时复用原来的键帽列表。
                    let keys = self
                        .shortcuts
                        .row_data(i)
                        .map(|row| row.keys)
                        .filter(|keys| keys.iter().eq(s.keys.iter().map(String::as_str)))
                        .unwrap_or_else(|| {
                            ModelRc::new(VecModel::from(
                                s.keys
                                    .into_iter()
                                    .map(SharedString::from)
                                    .collect::<Vec<_>>(),
                            ))
                        });
                    KeyboardShortcut {
                        keys,
                        count: s.count.into(),
                        value: s.value,
                    }
                })
                .collect(),
        );
        sync_model(
            &self.hours,
            v.hours
                .into_iter()
                .map(|h| KeyboardHour {
                    value: h.value,
                    tip: h.tip.into(),
                })
                .collect(),
        );
        d.set_loading(false);
    }
}

/// 维护提交后断开缓存旧应用 ID 的查询线程，忽略已经投递到 UI 的旧结果。
pub(super) fn data_changed() {
    STATE.with(|slot| {
        let Some(state) = slot.borrow().clone() else {
            return;
        };
        state.generation.set(state.generation.get().wrapping_add(1));
        state.tx.borrow_mut().take();
        state.busy.set(false);
    });
}

/// 起后台线程：串行处理刷新请求（积压时只做最新的一次），结果交回界面线程。
fn spawn_worker(generation: u64) -> mpsc::Sender<data::Job> {
    let (tx, rx) = mpsc::channel::<data::Job>();
    let spawned = std::thread::Builder::new()
        .name("keyboard-data".into())
        .spawn(move || {
            let mut worker = data::Worker::default();
            while let Ok(mut job) = rx.recv() {
                while let Ok(newer) = rx.try_recv() {
                    job = newer;
                }
                let out = worker.run(&job);
                let sent = slint::invoke_from_event_loop(move || {
                    STATE.with(|s| {
                        if let Some(state) = s.borrow().as_ref()
                            && state.generation.get() == generation
                        {
                            state.apply(out);
                        }
                    });
                });
                if sent.is_err() {
                    break; // 事件循环已经结束
                }
            }
        });
    if let Err(e) = spawned {
        echo_core::log_error!("键盘统计：启动后台查询线程失败：{e}");
    }
    tx
}
