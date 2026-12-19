//! 仪式（早安 / 收工 / 欢迎 / 里程碑）、成就解锁通知、通知历史。
//!
//! - 判定全部用 echo-core：`ritual::on_session_event`（内部写 `ritual_log` 防重复）、`card::take_first_run`、
//!   `achievements::evaluate`；
//! - 富内容卡片由 `Echo.exe --card <kind>` 显示（同目录，不等待）；Echo.exe 不存在或启动失败时退回发一条 Toast；
//! - 每条发出的通知都记进 `notification_log`。

use echo_core::achievements::{self, Unlocked};
use echo_core::daytime;
use echo_core::ipc::uri::EchoUri;
use echo_core::notifications as nk;
use echo_core::reminder::card::{self, CardKind};
use echo_core::reminder::copy::Message;
use echo_core::reminder::ritual::{
    self, MorningCard, RITUAL_MORNING, Ritual, SessionEvent, WrapUpCard,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow};

use crate::app::Daemon;
use crate::toast::{Action, Toast};
use crate::win::sibling_exe;

/// 用里程碑卡片（而不是普通 Toast）庆祝的成就。
const MILESTONES: &[&str] = &["hundred_days", "old_friend", "keys_1m", "marathon"];

/// 启动 `Echo.exe --card <kind> [args…]`，不等待。成功返回 `true`。
pub fn launch_card(kind: CardKind, args: &[String]) -> bool {
    let Some(exe) = sibling_exe("Echo.exe").filter(|p| p.exists()) else {
        echo_core::log_warn!("找不到 Echo.exe，卡片 {} 改发 Toast", kind.as_arg());
        return false;
    };
    // 让卡片小窗能拿到前台
    unsafe { AllowSetForegroundWindow(ASFW_ANY) };
    let mut params = vec!["--card", kind.as_arg()];
    params.extend(args.iter().map(String::as_str));
    match crate::security::spawn_ui(&exe, &params) {
        Ok(_) => {
            echo_core::log_info!("已启动卡片 {}", kind.as_arg());
            true
        }
        Err(e) => {
            echo_core::log_warn!("启动卡片 {} 失败：{e}", kind.as_arg());
            false
        }
    }
}

fn open_uri(page: &str) -> String {
    EchoUri::Open { page: page.into() }.to_uri()
}

impl Daemon {
    pub fn log_notification(&self, now: i64, kind: &str, title: &str, body: &str) {
        if let Err(e) = nk::log_notification(self.db.conn(), now, kind, title, body) {
            echo_core::log_warn!("写通知历史失败：{e}");
        }
    }

    /// 发卡片；失败时退回 Toast。无论哪种都记进通知历史。
    fn present_card(&mut self, kind: CardKind, args: &[String], msg: &Message, page: &str) {
        let now = crate::win::now_unix();
        if !launch_card(kind, args) {
            let toast = Toast {
                tag: kind.as_arg(),
                title: &msg.title,
                body: &msg.body,
                illustration: msg.illustration,
                launch: open_uri(page),
                actions: vec![Action::Protocol {
                    label: msg.button.into(),
                    uri: open_uri(page),
                }],
            };
            self.toaster.show(&toast);
        }
        self.log_notification(now, kind.as_arg(), &msg.title, &msg.body);
    }

    /// 安装后第一次运行：欢迎卡片（同时算作今天的早安，不再重复弹早安）。
    pub fn check_welcome(&mut self, now: i64) {
        match card::take_first_run(&self.db, now) {
            Ok(true) => {}
            Ok(false) => return,
            Err(e) => {
                echo_core::log_warn!("读取首次运行标记失败：{e}");
                return;
            }
        }
        let day = daytime::logical_day(now, self.config.day_start(), &self.tz);
        let _ = ritual::record_ritual(&self.db, day, RITUAL_MORNING);
        let msg = Message {
            title: "你好，我是波波".into(),
            body: "从今天起，我会安静地记住你和电脑的每一天\n所有记录都只留在这台电脑上".into(),
            button: "打开 Echo",
            illustration: "bobo-wave",
        };
        self.present_card(CardKind::Welcome, &[], &msg, "home");
    }

    /// 会话事件 → 仪式。暂停记录期间不打扰。
    pub fn on_ritual_event(&mut self, ev: SessionEvent) {
        if self.rec.is_paused() {
            return;
        }
        let now = crate::win::now_unix();
        match ritual::on_session_event(&self.db, ev, now, &self.config, &self.tz) {
            Ok(Some(Ritual::Morning(c))) => self.show_morning(&c, now),
            Ok(Some(Ritual::WrapUp(c))) => self.show_wrap_up(&c),
            Ok(None) => {}
            Err(e) => echo_core::log_warn!("仪式判定失败：{e}"),
        }
    }

    fn show_morning(&mut self, c: &MorningCard, now: i64) {
        let msg = ritual::morning_message(self.db.conn(), c, now, &self.config, &self.tz)
            .unwrap_or_else(|e| {
                echo_core::log_warn!("生成早安文案失败：{e}");
                Message {
                    title: "早上好".into(),
                    body: "新的一天，我在这儿".into(),
                    button: "开始今天",
                    illustration: "bobo-wave",
                }
            });
        let mut args = vec!["--day".to_string(), daytime::day_key(c.day)];
        if let Some(d) = c.recap {
            args.extend(["--recap".to_string(), daytime::day_key(d)]);
        }
        if let Some(d) = c.weekly_report {
            args.extend(["--weekly".to_string(), daytime::day_key(d)]);
        }
        let page = if c.weekly_report.is_some() {
            "report/weekly"
        } else {
            "home"
        };
        self.present_card(CardKind::Morning, &args, &msg, page);
    }

    fn show_wrap_up(&mut self, c: &WrapUpCard) {
        let msg = ritual::wrap_up_message(self.db.conn(), c, &self.config, &self.tz)
            .unwrap_or_else(|e| {
                echo_core::log_warn!("生成收工文案失败：{e}");
                Message {
                    title: "今日回响".into(),
                    body: "今天辛苦了".into(),
                    button: "收工啦",
                    illustration: "bobo-nap",
                }
            });
        let args = vec!["--day".to_string(), daytime::day_key(c.day)];
        self.present_card(CardKind::WrapUp, &args, &msg, "home");
    }

    /// 落盘成功后：增量评估成就，新解锁的发通知并记进「待庆祝」。
    pub fn evaluate_achievements(&mut self, now: i64) {
        let unlocked =
            match achievements::evaluate(&self.db, now, self.config.day_start(), &self.tz) {
                Ok(v) => v,
                Err(e) => {
                    echo_core::log_warn!("成就评估失败：{e}");
                    return;
                }
            };
        if unlocked.is_empty() {
            return;
        }
        let ids: Vec<&str> = unlocked.iter().map(|u| u.def.id).collect();
        if let Err(e) = achievements::push_pending_celebrations(&self.db, &ids) {
            echo_core::log_warn!("记录待庆祝成就失败：{e}");
        }
        for u in &unlocked {
            self.announce_achievement(u, now);
        }
    }

    fn announce_achievement(&mut self, u: &Unlocked, now: i64) {
        let d = u.def;
        echo_core::log_info!("解锁成就 {}", d.id);
        let title = format!("解锁成就：{}", d.name);
        if self.config.rituals.milestones
            && MILESTONES.contains(&d.id)
            && launch_card(
                CardKind::Milestone,
                &["--achievement".to_string(), d.id.to_string()],
            )
        {
            self.log_notification(now, nk::KIND_MILESTONE, &title, d.description);
            return;
        }
        let toast = Toast {
            tag: d.id,
            title: &title,
            body: d.description,
            illustration: "bobo-celebrate",
            launch: open_uri("achievements"),
            actions: vec![Action::Protocol {
                label: "去看看".into(),
                uri: open_uri("achievements"),
            }],
        };
        self.toaster.show(&toast);
        self.log_notification(now, nk::KIND_ACHIEVEMENT, &title, d.description);
    }
}
