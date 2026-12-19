//! 命名管道服务端（单线程，overlapped I/O + 事件）。
//!
//! 开 [`INSTANCES`] 个管道实例，每个一个手动重置事件；消息循环用 `MsgWaitForMultipleObjectsEx`
//! 同时等窗口消息和这些事件，事件触发时调用 [`PipeServer::poll`]。协议见 `echo_core::ipc`（一行一个 JSON）。

use echo_core::ipc::{MAX_LINE_BYTES, Request};
use windows_sys::Win32::Foundation::{
    ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, GetLastError, HANDLE, INVALID_HANDLE_VALUE, TRUE,
    WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, ResetEvent, SetEvent, WaitForSingleObject,
};

use crate::win::{OwnedHandle, wide};

pub const INSTANCES: usize = 4;
const BUF: u32 = 64 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum St {
    Connecting,
    ConnectedNow,
    Reading,
    Writing,
    Broken,
}

struct Instance {
    pipe: OwnedHandle,
    event: OwnedHandle,
    ov: OVERLAPPED,
    st: St,
    rbuf: Vec<u8>,
    chunk: [u8; 4096],
    wbuf: Vec<u8>,
}

pub struct PipeServer {
    // Box：OVERLAPPED 在 I/O 进行中地址不能变
    insts: Vec<Box<Instance>>,
}

/// 读到的一条请求；`Err` 表示格式错误（应回 Error 响应）。
pub type Incoming = (usize, Result<Request, String>);

impl PipeServer {
    pub fn start(name: &str) -> Option<PipeServer> {
        let wname = wide(name);
        let sa = if crate::security::is_elevated() {
            let sa = crate::security::SecurityAttrs::current_user_medium();
            if sa.is_none() {
                echo_core::log_warn!("构造跨完整性管道安全描述符失败，标准权限界面可能无法连接");
            }
            sa
        } else {
            None
        };
        let sa_ptr = sa.as_ref().map_or(std::ptr::null(), |s| s.as_ptr());
        let mut insts = Vec::with_capacity(INSTANCES);
        for i in 0..INSTANCES {
            let first = if i == 0 {
                FILE_FLAG_FIRST_PIPE_INSTANCE
            } else {
                0
            };
            let pipe = OwnedHandle(unsafe {
                CreateNamedPipeW(
                    wname.as_ptr(),
                    PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | first,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                    INSTANCES as u32,
                    BUF,
                    BUF,
                    0,
                    sa_ptr,
                )
            });
            if pipe.0 == INVALID_HANDLE_VALUE {
                echo_core::log_error!("创建命名管道失败：{}", unsafe { GetLastError() });
                if i == 0 {
                    return None;
                }
                break;
            }
            let event =
                OwnedHandle(unsafe { CreateEventW(std::ptr::null(), TRUE, 0, std::ptr::null()) });
            let mut inst = Box::new(Instance {
                pipe,
                event,
                ov: unsafe { std::mem::zeroed() },
                st: St::Broken,
                rbuf: Vec::new(),
                chunk: [0; 4096],
                wbuf: Vec::new(),
            });
            inst.connect();
            insts.push(inst);
        }
        Some(PipeServer { insts })
    }

    /// 给 `MsgWaitForMultipleObjectsEx` 用的事件句柄。
    pub fn handles(&self) -> Vec<HANDLE> {
        self.insts.iter().map(|i| i.event.0).collect()
    }

    /// 第 `i` 个事件触发了：推进状态机，读到完整一行时返回请求。
    pub fn poll(&mut self, i: usize) -> Option<Incoming> {
        let inst = self.insts.get_mut(i)?;
        inst.advance().map(|r| (i, r))
    }

    /// 回一行响应（异步写，完成后继续读下一条）。
    pub fn reply(&mut self, i: usize, line: String) {
        if let Some(inst) = self.insts.get_mut(i) {
            inst.write(line.into_bytes());
        }
    }

    /// 回一行响应并等它写完（最多 1 秒），用于退出前。
    pub fn reply_blocking(&mut self, i: usize, line: String) {
        if let Some(inst) = self.insts.get_mut(i) {
            inst.write(line.into_bytes());
            if inst.st == St::Writing {
                unsafe {
                    if WaitForSingleObject(inst.event.0, 1000) != WAIT_OBJECT_0 {
                        CancelIoEx(inst.pipe.0, &inst.ov);
                    }
                }
            }
        }
    }
}

impl Instance {
    fn begin(&mut self) {
        unsafe { ResetEvent(self.event.0) };
        self.ov = unsafe { std::mem::zeroed() };
        self.ov.hEvent = self.event.0;
    }

    fn connect(&mut self) {
        self.rbuf.clear();
        self.begin();
        let ok = unsafe { ConnectNamedPipe(self.pipe.0, &mut self.ov) } != 0;
        let err = unsafe { GetLastError() };
        self.st = if ok || err == ERROR_IO_PENDING {
            St::Connecting
        } else if err == ERROR_PIPE_CONNECTED {
            unsafe { SetEvent(self.event.0) };
            St::ConnectedNow
        } else {
            echo_core::log_warn!("ConnectNamedPipe 失败：{err}");
            St::Broken
        };
    }

    fn reset(&mut self) {
        unsafe { DisconnectNamedPipe(self.pipe.0) };
        self.connect();
    }

    fn read(&mut self) {
        self.begin();
        let ok = unsafe {
            ReadFile(
                self.pipe.0,
                self.chunk.as_mut_ptr(),
                self.chunk.len() as u32,
                std::ptr::null_mut(),
                &mut self.ov,
            )
        } != 0;
        if ok || unsafe { GetLastError() } == ERROR_IO_PENDING {
            self.st = St::Reading;
        } else {
            self.reset();
        }
    }

    fn write(&mut self, data: Vec<u8>) {
        self.wbuf = data;
        self.begin();
        let ok = unsafe {
            WriteFile(
                self.pipe.0,
                self.wbuf.as_ptr(),
                self.wbuf.len() as u32,
                std::ptr::null_mut(),
                &mut self.ov,
            )
        } != 0;
        if ok || unsafe { GetLastError() } == ERROR_IO_PENDING {
            self.st = St::Writing;
        } else {
            self.reset();
        }
    }

    fn result(&mut self) -> Option<u32> {
        let mut n = 0u32;
        let ok = unsafe { GetOverlappedResult(self.pipe.0, &self.ov, &mut n, 0) } != 0;
        ok.then_some(n)
    }

    /// 缓冲里有完整一行就取出来解析。
    fn take_line(&mut self) -> Option<Result<Request, String>> {
        let pos = self.rbuf.iter().position(|&b| b == b'\n')?;
        let line: Vec<u8> = self.rbuf.drain(..=pos).collect();
        let text = String::from_utf8_lossy(&line);
        Some(Request::from_line(&text).map_err(|e| e.to_string()))
    }

    fn advance(&mut self) -> Option<Result<Request, String>> {
        match self.st {
            St::Broken => {
                unsafe { ResetEvent(self.event.0) };
                None
            }
            St::ConnectedNow => {
                self.read();
                None
            }
            St::Connecting => {
                match self.result() {
                    Some(_) => self.read(),
                    None => self.reset(),
                }
                None
            }
            St::Reading => {
                let Some(n) = self.result() else {
                    self.reset();
                    return None;
                };
                self.rbuf.extend_from_slice(&self.chunk[..n as usize]);
                if let Some(req) = self.take_line() {
                    unsafe { ResetEvent(self.event.0) };
                    return Some(req);
                }
                if self.rbuf.len() > MAX_LINE_BYTES {
                    self.reset();
                } else {
                    self.read();
                }
                None
            }
            St::Writing => {
                if self.result().is_none() {
                    self.reset();
                    return None;
                }
                self.wbuf = Vec::new();
                // 客户端可能一次发了多行
                if let Some(req) = self.take_line() {
                    unsafe { ResetEvent(self.event.0) };
                    return Some(req);
                }
                self.read();
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_core::ipc::Response;
    use std::time::Duration;
    use windows_sys::Win32::System::Threading::WaitForMultipleObjects;

    #[test]
    fn serves_requests_over_overlapped_pipe() {
        let name = format!(r"\\.\pipe\Echo.test.{}", std::process::id());
        let mut server = PipeServer::start(&name).expect("创建管道");
        let handles = server.handles();
        let client_name = name.clone();
        let client = std::thread::spawn(move || {
            let a =
                crate::client::request_at(&client_name, &Request::Status, Duration::from_secs(5));
            let b = crate::client::request_at(&client_name, &Request::Quit, Duration::from_secs(5));
            (a.unwrap(), b.unwrap())
        });
        let mut served = 0;
        let start = std::time::Instant::now();
        while served < 2 && start.elapsed() < Duration::from_secs(10) {
            let r =
                unsafe { WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, 1000) };
            if !(WAIT_OBJECT_0..WAIT_OBJECT_0 + handles.len() as u32).contains(&r) {
                continue;
            }
            if let Some((i, req)) = server.poll((r - WAIT_OBJECT_0) as usize) {
                let resp = match req.unwrap() {
                    Request::Status => Response::Error {
                        message: "status".into(),
                    },
                    _ => Response::Ok,
                };
                server.reply(i, resp.to_line());
                served += 1;
            }
        }
        let (a, b) = client.join().unwrap();
        assert_eq!(
            a,
            Response::Error {
                message: "status".into()
            }
        );
        assert_eq!(b, Response::Ok);
    }
}
