//! `AppCtx`：各页面共享的上下文（只读数据库、配置、daemon 管道客户端、页面切换事件）。
//!
//! 界面进程只读数据库；要改的东西（设置）写 config.toml，再通知 daemon 重新加载。

use std::cell::{Ref, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};

use echo_core::Db;
use echo_core::config::Config;
use echo_core::ipc::Request;

use crate::Page;
use crate::ipc_client::{DEFAULT_TIMEOUT, request};

type PageListener = Box<dyn Fn(Page)>;

pub struct AppCtx {
    config_path: Option<PathBuf>,
    config: RefCell<Config>,
    db_path: Option<PathBuf>,
    /// 第一次用到时才打开；打不开（daemon 还没建库）时下次再试
    db: RefCell<Option<Db>>,
    pub pipe: PipeClient,
    page_listeners: RefCell<Vec<PageListener>>,
}

impl AppCtx {
    pub fn load() -> Rc<Self> {
        let config_path = echo_core::paths::config_path().ok();
        let config = config_path
            .as_deref()
            .map(Config::load_or_default)
            .unwrap_or_default();
        Rc::new(AppCtx {
            config_path,
            config: RefCell::new(config),
            db_path: echo_core::paths::db_path().ok(),
            db: RefCell::new(None),
            pipe: PipeClient::new(),
            page_listeners: RefCell::new(Vec::new()),
        })
    }

    /// 当前配置（只读借用，别跨回调持有）。
    pub fn config(&self) -> Ref<'_, Config> {
        self.config.borrow()
    }

    /// 修改配置：写回 config.toml，并通知 daemon 重新加载。保存失败返回 false（内存里的修改仍然生效）。
    pub fn update_config(&self, f: impl FnOnce(&mut Config)) -> bool {
        let mut cfg = self.config.borrow_mut();
        f(&mut cfg);
        self.save_config(&cfg)
    }

    /// 记录范围和时区必须与后台一致，保存失败时继续使用上一次的配置。
    pub fn update_record(&self, f: impl FnOnce(&mut echo_core::config::Record)) -> bool {
        let mut next = self.config().clone();
        f(&mut next.record);
        if !self.save_config(&next) {
            return false;
        }
        self.config.replace(next);
        true
    }

    fn save_config(&self, cfg: &Config) -> bool {
        let Some(path) = &self.config_path else {
            return false;
        };
        match cfg.save(path) {
            Ok(()) => {
                self.pipe.reload_config();
                true
            }
            Err(e) => {
                echo_core::log_error!("保存配置失败：{e}");
                false
            }
        }
    }

    /// 用只读数据库做查询。数据库还不存在 / 打不开时返回 `None`（页面应显示空状态）。
    pub fn with_db<R>(&self, f: impl FnOnce(&Db) -> R) -> Option<R> {
        let mut slot = self.db.borrow_mut();
        if slot.is_none() {
            let path = self.db_path.as_ref()?;
            match Db::open_readonly(path) {
                Ok(db) => *slot = Some(db),
                Err(e) => {
                    echo_core::log_warn!("打开数据库失败：{e}");
                    return None;
                }
            }
        }
        slot.as_ref().map(f)
    }

    /// 页面被切换到前台时回调（第一次显示时加载数据、每次进入时刷新等）。
    pub fn on_page_shown(&self, f: impl Fn(Page) + 'static) {
        self.page_listeners.borrow_mut().push(Box::new(f));
    }

    pub(crate) fn page_shown(&self, page: Page) {
        for f in self.page_listeners.borrow().iter() {
            f(page);
        }
    }
}

/// 设置操作按提交顺序在同一线程执行。统计页仍用各自的查询线程，避免互相排队。
type PipeJob = Box<dyn FnOnce(&str) + Send>;

struct Worker {
    tx: mpsc::Sender<PipeJob>,
    handle: JoinHandle<()>,
}

pub struct PipeClient {
    name: String,
    worker: RefCell<Option<Worker>>,
    reload_pending: Arc<AtomicBool>,
}

impl PipeClient {
    fn new() -> Self {
        PipeClient {
            name: echo_core::ipc::pipe_name_for_current_user(),
            worker: RefCell::default(),
            reload_pending: Arc::default(),
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    fn spawn(&self) -> std::io::Result<Worker> {
        let name = self.name.clone();
        let (tx, rx) = mpsc::channel::<PipeJob>();
        let handle = thread::Builder::new()
            .name("settings-ipc".into())
            .spawn(move || {
                for job in rx {
                    job(&name);
                }
            })?;
        Ok(Worker { tx, handle })
    }

    pub fn enqueue(&self, job: impl FnOnce(&str) + Send + 'static) {
        let mut slot = self.worker.borrow_mut();
        if slot.is_none() {
            match self.spawn() {
                Ok(worker) => *slot = Some(worker),
                Err(e) => {
                    // 资源不足时仍执行用户提交的操作。
                    echo_core::log_warn!("启动设置线程失败：{e}");
                    drop(slot);
                    job(&self.name);
                    return;
                }
            }
        }
        if let Some(worker) = slot.as_ref()
            && let Err(e) = worker.tx.send(Box::new(job))
        {
            *slot = None;
            drop(slot);
            e.0(&self.name);
        }
    }

    fn reload_config(&self) {
        // 文件已原子写入，队列中尚未开始的重载会读到最新内容。
        let pending = self.reload_pending.clone();
        if !pending.swap(true, Ordering::Relaxed) {
            self.enqueue(move |pipe| {
                pending.store(false, Ordering::Relaxed);
                if let Err(e) = request(pipe, &Request::ReloadConfig, DEFAULT_TIMEOUT) {
                    echo_core::log_info!("通知 daemon 重新加载配置失败（可能没在运行）：{e}");
                }
            });
        }
    }

    /// 窗口关闭后再等待，避免刚切换开关就退出时丢掉最后一个命令。
    pub fn finish(&self) {
        if let Some(Worker { tx, handle }) = self.worker.take() {
            drop(tx);
            if handle.join().is_err() {
                echo_core::log_error!("设置线程异常退出");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_jobs_are_ordered_and_drained_on_exit() {
        let client = PipeClient::new();
        let (tx, rx) = mpsc::channel();
        for index in 0..10 {
            let tx = tx.clone();
            client.enqueue(move |_| tx.send(index).unwrap());
        }
        client.finish();
        assert!(rx.try_iter().eq(0..10));
    }
}
