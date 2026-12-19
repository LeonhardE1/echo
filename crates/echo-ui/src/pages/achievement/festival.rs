//! 节日彩蛋在界面里的两处：主页问候区（节日插画 + 节日文案替换今日一句）、设置页的「生日」行。
//!
//! 判断逻辑在 `echo_core::festival`；这里只负责取生日 / 安装日期、按天缓存结果，以及生日的读写。

use std::cell::RefCell;
use std::rc::Rc;

use echo_core::daytime::local_date;
use echo_core::festival;
use slint::ComponentHandle;
use time::Date;

use crate::app::AppCtx;
use crate::{AppWindow, BirthdayData, BoboPose};

/// 节日当天：(节日插画, 波波的节日文案)
type Festive = Option<(BoboPose, String)>;

thread_local! {
    /// 当天的结果（换天、改生日后重新算）
    static CACHE: RefCell<Option<(Date, Festive)>> = const { RefCell::new(None) };
}

use crate::clock::now_unix;

/// 插画名 → 波波姿势（与 `echo_core::festival` 的插画名一致）。
fn pose(illustration: &str) -> BoboPose {
    match illustration {
        "bobo-newyear" => BoboPose::Newyear,
        "bobo-birthday" => BoboPose::Birthday,
        "bobo-1024" => BoboPose::Coder,
        "bobo-anniversary" => BoboPose::Anniversary,
        _ => BoboPose::Celebrate,
    }
}

/// 今天是节日时返回（节日插画, 波波的节日文案）；关闭了「节日彩蛋」或不是节日返回 `None`。
pub fn today(ctx: &AppCtx) -> Festive {
    if !ctx.config().rituals.holidays {
        return None;
    }
    let date = local_date(now_unix(), &ctx.config().record.time_zone());
    if let Some(hit) = CACHE.with(|c| {
        c.borrow()
            .as_ref()
            .filter(|(d, _)| *d == date)
            .map(|(_, v)| v.clone())
    }) {
        return hit;
    }
    let birthday = ctx
        .config()
        .rituals
        .birthday
        .as_deref()
        .and_then(festival::parse_birthday);
    let installed = ctx
        .with_db(|db| db.installed_at().ok().flatten())
        .flatten()
        .map(|ts| local_date(ts, &ctx.config().record.time_zone()));
    let value = festival::festival_for(date, birthday, installed).map(|f| {
        // 同一天固定用同一句，刷新时不跳来跳去
        let seed = date.to_julian_day().unsigned_abs() as u64;
        (pose(f.illustration), f.line(seed).to_string())
    });
    CACHE.with(|c| *c.borrow_mut() = Some((date, value.clone())));
    value
}

fn invalidate() {
    CACHE.with(|c| *c.borrow_mut() = None);
}

/// 设置页「通用 → 生日」。
pub fn setup(ui: &AppWindow, ctx: &Rc<AppCtx>) {
    let data = ui.global::<BirthdayData>();
    let (m, d) = ctx
        .config()
        .rituals
        .birthday
        .as_deref()
        .and_then(festival::parse_birthday)
        .unwrap_or((0, 0));
    show(&data, m, d);

    {
        let (weak, ctx) = (ui.as_weak(), ctx.clone());
        data.on_changed(move |m, d| {
            let Some(ui) = weak.upgrade() else { return };
            let data = ui.global::<BirthdayData>();
            let m = u8::try_from(m.clamp(0, 12)).unwrap_or(0);
            let mut d = u8::try_from(d.clamp(0, 31)).unwrap_or(0);
            // 换到天数更少的月份时，把日期夹到月底
            if m > 0 && d > festival::max_days_in_month(m) {
                d = festival::max_days_in_month(m);
            }
            show(&data, m, d);
            if m > 0 && d > 0 {
                ctx.update_config(|cfg| {
                    cfg.rituals.birthday = Some(festival::format_birthday(m, d));
                });
                invalidate();
            }
        });
    }
    {
        let (weak, ctx) = (ui.as_weak(), ctx.clone());
        data.on_clear(move || {
            let Some(ui) = weak.upgrade() else { return };
            show(&ui.global::<BirthdayData>(), 0, 0);
            if ctx.config().rituals.birthday.is_some() {
                ctx.update_config(|cfg| cfg.rituals.birthday = None);
            }
            invalidate();
        });
    }
}

fn show(data: &BirthdayData<'_>, month: u8, day: u8) {
    data.set_month_index(i32::from(month) - 1);
    data.set_day(i32::from(day));
    data.set_max_day(i32::from(festival::max_days_in_month(month)));
}
