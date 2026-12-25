//! 独占维护操作。无论后台是否在线，保留单实例句柄直到操作和恢复都完成。
//! UI 线程持有的第二把锁同时用作存活信号，不依赖导入时长或 Wall Clock。

use std::io;
use std::ptr::null;
use std::time::Duration;

use echo_core::ipc::{DAEMON_MUTEX, MAINTENANCE_MUTEX, Request, Response};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, TRUE,
};
use windows_sys::Win32::System::Threading::{CreateMutexW, ReleaseMutex};

use crate::ipc_client::request;
use crate::window::wide;

struct Lock {
    handle: HANDLE,
    owned: bool,
}

impl Lock {
    fn open(base: &str) -> Result<Self, String> {
        let name = wide(&echo_core::paths::instance_name(base));
        // SAFETY: name 是 NUL 结尾的 UTF-16。只有新建时取得所有权。
        let handle = unsafe { CreateMutexW(null(), TRUE, name.as_ptr()) };
        let error = unsafe { GetLastError() };
        if handle.is_null() {
            return Err(format!(
                "无法确认后台状态：{}",
                io::Error::from_raw_os_error(error as i32)
            ));
        }
        Ok(Self {
            handle,
            owned: error != ERROR_ALREADY_EXISTS,
        })
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        // SAFETY: Lock 不跨线程；只释放本线程拥有的锁，句柄仅关闭一次。
        unsafe {
            if self.owned {
                ReleaseMutex(self.handle);
            }
            CloseHandle(self.handle);
        }
    }
}

fn confirm(reply: io::Result<Response>) -> Result<(), String> {
    match reply {
        Ok(Response::Ok) => Ok(()),
        Ok(Response::Error { message }) => Err(format!("后台拒绝操作：{message}")),
        Ok(_) => Err("后台响应异常，请检查版本".into()),
        Err(e) if e.kind() == io::ErrorKind::TimedOut => Err("等待后台响应超时".into()),
        Err(e) => Err(format!("后台实例存在但通信失败：{e}")),
    }
}

/// 已提交的写入与未确认的后台恢复分开报告，避免用户误以为事务失败。
pub fn run<T>(
    pipe: &str,
    operation: impl FnOnce() -> Result<T, String>,
) -> Result<(T, Option<String>), String> {
    run_locked(pipe, operation, MAINTENANCE_MUTEX, DAEMON_MUTEX)
}

fn run_locked<T>(
    pipe: &str,
    operation: impl FnOnce() -> Result<T, String>,
    lease_name: &str,
    instance_name: &str,
) -> Result<(T, Option<String>), String> {
    let lease = Lock::open(lease_name)?;
    if !lease.owned {
        return Err("另一项数据操作尚未结束，请稍后重试".into());
    }
    let instance = Lock::open(instance_name)?;
    if instance.owned {
        return operation().map(|value| (value, None));
    }
    let send = |req| confirm(request(pipe, &req, Duration::from_secs(5)));
    send(Request::BeginMaintenance)?;
    let result = operation();
    drop(lease);
    let warning = send(Request::EndMaintenance)
        .err()
        .map(|e| format!("后台恢复未确认（{e}），请检查记录状态"));
    match (result, warning) {
        (Ok(value), warning) => Ok((value, warning)),
        (Err(e), Some(w)) => Err(format!("{e}。{w}")),
        (Err(e), None) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_blocks_restart_and_missing_pipe_never_writes() {
        let name = format!(r"Local\Echo.test-daemon-{}", std::process::id());
        let lease = format!("{name}.lease");
        let pipe = format!(r"\\.\pipe\Echo.test-absent-{}", std::process::id());
        let result = run_locked(
            &pipe,
            || {
                assert!(!Lock::open(&name).unwrap().owned);
                assert!(!Lock::open(&lease).unwrap().owned);
                Ok(42)
            },
            &lease,
            &name,
        );
        assert_eq!(result, Ok((42, None)));
        let instance = Lock::open(&name).unwrap();
        assert!(instance.owned);
        let result = run_locked::<()>(&pipe, || panic!("未确认落盘却写入"), &lease, &name);
        assert!(result.unwrap_err().contains("通信失败"));
    }

    #[test]
    fn timeout_rejection_and_unexpected_responses_are_distinct_failures() {
        assert!(
            confirm(Err(io::ErrorKind::TimedOut.into()))
                .unwrap_err()
                .contains("超时")
        );
        assert!(
            confirm(Ok(Response::Error {
                message: "写入失败".into()
            }))
            .unwrap_err()
            .contains("写入失败")
        );
        assert!(confirm(Ok(Response::LiveDelta(Default::default()))).is_err());
    }
}
