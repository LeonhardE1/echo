//! 导入 / 删除期间保持暂停。只有操作线程释放锁或意外退出才允许恢复。
//! 不修改用户暂停元数据，后台重启也能沿用原始截止时间。

use echo_core::ipc::{MAINTENANCE_MUTEX, Response};
use windows_sys::Win32::Foundation::{FALSE, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{
    OpenMutexW, ReleaseMutex, SYNCHRONIZATION_SYNCHRONIZE, WaitForSingleObject,
};

use crate::app::Daemon;
use crate::scheduler::Scheduler;
use crate::win::{OwnedHandle, now_unix, wide};

fn released(lock: &OwnedHandle) -> bool {
    // SAFETY: 句柄在整个检查期间有效，绝不阻塞消息线程。
    match unsafe { WaitForSingleObject(lock.0, 0) } {
        WAIT_OBJECT_0 | WAIT_ABANDONED => {
            unsafe { ReleaseMutex(lock.0) };
            true
        }
        WAIT_TIMEOUT => false,
        _ => {
            echo_core::log_error!("检查维护锁失败：{}", std::io::Error::last_os_error());
            false
        }
    }
}

impl Daemon {
    pub fn begin_maintenance(&mut self) -> Response {
        let name = wide(echo_core::paths::instance_name(MAINTENANCE_MUTEX));
        // SAFETY: name 是 NUL 结尾的 UTF-16，OwnedHandle 负责关闭。
        let lock =
            OwnedHandle(unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, FALSE, name.as_ptr()) });
        self.pause_for_maintenance(lock)
    }

    fn pause_for_maintenance(&mut self, lock: OwnedHandle) -> Response {
        if !lock.is_valid() || released(&lock) {
            return Response::Error {
                message: "数据操作已取消或无法访问维护锁".into(),
            };
        }
        self.maintenance = Some(lock);
        let now = now_unix();
        self.rec.set_paused(true, now);
        self.input.reset();
        if !self.flush_batch(now, now) {
            self.maintenance = None;
            self.restore_recording();
            return Response::Error {
                message: "后台记录未能全部写入数据库".into(),
            };
        }
        self.refresh_tray(now);
        Response::Ok
    }

    /// UI 正常结束时立即调用。IPC 失败、UI 崩溃时由下一次 tick 补做。
    pub fn finish_maintenance(&mut self) -> bool {
        let Some(lock) = &self.maintenance else {
            return true;
        };
        if !released(lock) {
            return false;
        }
        self.maintenance = None;
        // 暂停期间可能收到锁屏等系统事件，保留这些待写事件。
        self.apps.clear();
        self.scheduler = Scheduler::load(&self.db);
        self.restore_recording();
        true
    }

    fn restore_recording(&mut self) {
        let now = now_unix();
        if self.paused_until.is_some_and(|until| until <= now) {
            self.resume(now);
        } else if self.paused_until.is_none() {
            self.rec.set_paused(false, now);
            self.sync_foreground();
            self.refresh_tray(now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_core::Db;
    use echo_core::ipc::Request;
    use echo_core::model::SysEventKind;
    use std::ptr::{null, null_mut};
    use std::sync::mpsc;
    use windows_sys::Win32::Foundation::TRUE;
    use windows_sys::Win32::System::Threading::CreateMutexW;

    // 模拟另一个进程持锁，线程退出时不主动释放以覆盖 WAIT_ABANDONED。
    fn with_lock(test: impl FnOnce(OwnedHandle, &mut dyn FnMut())) {
        let (tx, rx) = mpsc::channel();
        let (done, wait) = mpsc::channel();
        let owner = std::thread::spawn(move || {
            // 句柄转交测试线程，锁的所有权仍属于创建线程。
            let handle = unsafe { CreateMutexW(null(), TRUE, null()) };
            tx.send(handle as usize).unwrap();
            let _ = wait.recv();
        });
        let lock = OwnedHandle(rx.recv().unwrap() as _);
        let mut thread = Some(owner);
        test(lock, &mut || {
            done.send(()).unwrap();
            thread.take().unwrap().join().unwrap();
        });
    }

    fn daemon() -> Daemon {
        let mut d = Daemon::new(
            null_mut(),
            Db::open_in_memory().unwrap(),
            Default::default(),
            Default::default(),
        );
        // 保证测试不读取实际前台应用。
        d.rec.set_locked(true, now_unix());
        d.rec.push_event(SysEventKind::Lock, now_unix());
        d
    }

    #[test]
    fn failed_flush_rejects_maintenance_and_keeps_pending_data() {
        with_lock(|lock, _| {
            let mut d = daemon();
            d.db.conn().execute_batch("PRAGMA query_only=ON").unwrap();
            assert!(matches!(
                d.pause_for_maintenance(lock),
                Response::Error { .. }
            ));
            assert!(!d.rec.pending().is_empty());
            assert!(!d.rec.is_paused());
            assert!(d.maintenance.is_none());
        });
    }

    #[test]
    fn pause_deadline_and_owner_exit() {
        for remaining in [None, Some(37), Some(-1)] {
            with_lock(|lock, abandon| {
                let mut d = daemon();
                let deadline = remaining.map(|seconds| now_unix() + seconds);
                if let Some(until) = deadline {
                    d.paused_until = Some(until);
                    d.db.meta_set(crate::app::META_PAUSE, &until.to_string())
                        .unwrap();
                    d.rec.set_paused(true, now_unix());
                }
                d.apps.insert("test.exe".into(), 4);
                assert_eq!(d.pause_for_maintenance(lock), Response::Ok);
                assert!(d.rec.pending().is_empty());
                assert!(matches!(
                    d.handle_request(Request::Resume).0,
                    Response::Error { .. }
                ));
                assert!(!d.finish_maintenance());
                d.tick();
                assert!(d.rec.is_paused());
                assert_eq!(d.paused_until, deadline);
                abandon();
                assert!(d.finish_maintenance());
                assert!(d.apps.is_empty());
                let expected = deadline.filter(|&until| until > now_unix());
                assert_eq!(d.paused_until, expected);
                assert_eq!(d.rec.is_paused(), expected.is_some());
                let stored = d.db.meta_get(crate::app::META_PAUSE).unwrap();
                assert_eq!(stored.and_then(|s| s.parse::<i64>().ok()), expected);
                assert!(d.finish_maintenance());
            });
        }
    }
}
