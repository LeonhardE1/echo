//! `EchoDaemon.exe --quit`：让正在运行的实例落盘退出，并等它真正退出（最多 5 秒）。
//!
//! 安装 / 卸载程序和 UI 都依赖这个约定。退出码：0 = 已退出或本来就没在运行，1 = 超时。

use std::time::{Duration, Instant};

use echo_core::ipc::{self, Request, Response};
use windows_sys::Win32::Foundation::{
    ERROR_IO_PENDING, ERROR_PIPE_BUSY, FALSE, GENERIC_READ, GENERIC_WRITE, GetLastError,
    INVALID_HANDLE_VALUE, TRUE, WAIT_ABANDONED, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, OPEN_EXISTING, ReadFile, WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::WaitNamedPipeW;
use windows_sys::Win32::System::Threading::{
    CreateEventW, OpenMutexW, ReleaseMutex, SYNCHRONIZATION_SYNCHRONIZE, WaitForSingleObject,
};

use crate::win::{OwnedHandle, wide};

pub use ipc::DAEMON_MUTEX as MUTEX_NAME;
const QUIT_WAIT: Duration = Duration::from_secs(5);

pub fn quit_running() -> i32 {
    let name = wide(echo_core::paths::instance_name(MUTEX_NAME));
    let mutex =
        OwnedHandle(unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, FALSE, name.as_ptr()) });
    if !mutex.is_valid() {
        echo_core::log_info!("--quit：没有正在运行的实例");
        return 0;
    }
    let start = Instant::now();
    match request(&Request::Quit, Duration::from_secs(3)) {
        Ok(resp) => echo_core::log_info!("--quit：daemon 回复 {resp:?}"),
        Err(e) => echo_core::log_warn!("--quit：发送失败：{e}"),
    }
    // daemon 的主线程一直持有这个 Mutex，进程退出后我们会以 WAIT_ABANDONED 拿到它
    let left = QUIT_WAIT.saturating_sub(start.elapsed());
    let r = unsafe { WaitForSingleObject(mutex.0, left.as_millis() as u32) };
    if r == WAIT_OBJECT_0 || r == WAIT_ABANDONED {
        unsafe { ReleaseMutex(mutex.0) };
        echo_core::log_info!("--quit：daemon 已退出");
        0
    } else {
        echo_core::log_warn!("--quit：等待 daemon 退出超时");
        1
    }
}

/// 发一个请求，等一行响应。
pub fn request(req: &Request, timeout: Duration) -> std::io::Result<Response> {
    request_at(&ipc::pipe_name_for_current_user(), req, timeout)
}

pub fn request_at(pipe_name: &str, req: &Request, timeout: Duration) -> std::io::Result<Response> {
    let deadline = Instant::now() + timeout;
    let name = wide(pipe_name);
    let pipe = loop {
        let h = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                std::ptr::null_mut(),
            )
        };
        if h != INVALID_HANDLE_VALUE {
            break OwnedHandle(h);
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(ERROR_PIPE_BUSY as i32) || Instant::now() >= deadline {
            return Err(err);
        }
        unsafe { WaitNamedPipeW(name.as_ptr(), 500) };
    };
    let event = OwnedHandle(unsafe { CreateEventW(std::ptr::null(), TRUE, 0, std::ptr::null()) });

    let line = req.to_line().into_bytes();
    io(&pipe, &event, deadline, |ov| unsafe {
        WriteFile(
            pipe.0,
            line.as_ptr(),
            line.len() as u32,
            std::ptr::null_mut(),
            ov,
        )
    })?;

    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    while !buf.contains(&b'\n') {
        let n = io(&pipe, &event, deadline, |ov| unsafe {
            ReadFile(
                pipe.0,
                chunk.as_mut_ptr(),
                chunk.len() as u32,
                std::ptr::null_mut(),
                ov,
            )
        })?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n as usize]);
        if buf.len() > ipc::MAX_LINE_BYTES {
            return Err(std::io::Error::other("响应过长"));
        }
    }
    Response::from_line(&String::from_utf8_lossy(&buf))
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// 发起一次 overlapped I/O 并等它完成（超过 deadline 就取消）。
fn io(
    pipe: &OwnedHandle,
    event: &OwnedHandle,
    deadline: Instant,
    start: impl FnOnce(*mut OVERLAPPED) -> i32,
) -> std::io::Result<u32> {
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.hEvent = event.0;
    let ok = start(&mut ov) != 0;
    if !ok && unsafe { GetLastError() } != ERROR_IO_PENDING {
        return Err(std::io::Error::last_os_error());
    }
    let left = deadline.saturating_duration_since(Instant::now());
    if unsafe { WaitForSingleObject(event.0, left.as_millis() as u32) } != WAIT_OBJECT_0 {
        unsafe {
            CancelIoEx(pipe.0, &ov);
            let mut n = 0;
            GetOverlappedResult(pipe.0, &ov, &mut n, TRUE);
        }
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "管道超时",
        ));
    }
    let mut n = 0u32;
    if unsafe { GetOverlappedResult(pipe.0, &ov, &mut n, FALSE) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(n)
}
