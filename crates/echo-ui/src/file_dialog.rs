//! 系统「打开文件」对话框（IFileOpenDialog）：导入 echo-export.json 时选择文件。
//!
//! 与 `pages/report/export.rs` 一样手写少量 COM vtable 调用（windows-sys 没有方法封装）。

use std::ffi::{OsString, c_void};
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
};
use windows_sys::Win32::UI::Shell::{
    FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, FileOpenDialog, SIGDN_FILESYSPATH,
};
use windows_sys::core::{GUID, HRESULT, PCWSTR, PWSTR};

use crate::window::wide;

const IID_IFILEOPENDIALOG: GUID = GUID::from_u128(0xd57c7288_d4ad_4768_be02_9d969532d960);

#[repr(C)]
struct FilterSpec {
    name: PCWSTR,
    spec: PCWSTR,
}

type Unknown = *mut *const usize;

/// 按 vtable 下标取方法指针。
///
/// # Safety
/// `obj` 必须是有效的 COM 对象，`index` 必须在它的 vtable 范围内，`F` 是对应方法的签名。
unsafe fn method<F: Copy>(obj: Unknown, index: usize) -> F {
    // SAFETY: 调用方保证 obj 有效、index 在范围内
    unsafe {
        let vtbl = *obj;
        let f = *vtbl.add(index);
        std::mem::transmute_copy(&f)
    }
}

/// # Safety
/// `obj` 是有效的 COM 对象。
unsafe fn release(obj: Unknown) {
    // SAFETY: IUnknown::Release 在下标 2
    unsafe {
        let f: unsafe extern "system" fn(Unknown) -> u32 = method(obj, 2);
        f(obj);
    }
}

fn ok(hr: HRESULT) -> Option<()> {
    (hr >= 0).then_some(())
}

/// 弹出「打开」对话框选择 `.json` 文件，取消返回 `None`。
pub fn choose_json(owner: Option<HWND>) -> Option<PathBuf> {
    // SAFETY: 标准的 COM 调用序列；接口指针用完 Release，字符串在调用期间保持存活。
    unsafe {
        // winit 已在界面线程初始化过 OLE（STA），重复初始化返回 S_FALSE，不影响
        let _ = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
        let mut dlg: Unknown = std::ptr::null_mut();
        ok(CoCreateInstance(
            &FileOpenDialog,
            std::ptr::null_mut(),
            CLSCTX_INPROC_SERVER,
            &IID_IFILEOPENDIALOG,
            (&raw mut dlg).cast(),
        ))?;
        let result = run_dialog(dlg, owner);
        release(dlg);
        result
    }
}

/// # Safety
/// `dlg` 是有效的 IFileOpenDialog。
unsafe fn run_dialog(dlg: Unknown, owner: Option<HWND>) -> Option<PathBuf> {
    let (json_name, json_spec, title) = (
        wide("Echo 导出 JSON"),
        wide("*.json"),
        wide("选择 Echo 导出的 echo-export.json"),
    );
    let filters = [FilterSpec {
        name: json_name.as_ptr(),
        spec: json_spec.as_ptr(),
    }];
    // SAFETY: IFileDialog 的 vtable：4 SetFileTypes、9 SetOptions、10 GetOptions、
    // 17 SetTitle、20 GetResult；IModalWindow::Show 在 3。
    unsafe {
        let set_types: unsafe extern "system" fn(Unknown, u32, *const FilterSpec) -> HRESULT =
            method(dlg, 4);
        let get_opts: unsafe extern "system" fn(Unknown, *mut u32) -> HRESULT = method(dlg, 10);
        let set_opts: unsafe extern "system" fn(Unknown, u32) -> HRESULT = method(dlg, 9);
        let set_title: unsafe extern "system" fn(Unknown, PCWSTR) -> HRESULT = method(dlg, 17);
        let show: unsafe extern "system" fn(Unknown, HWND) -> HRESULT = method(dlg, 3);
        let get_result: unsafe extern "system" fn(Unknown, *mut Unknown) -> HRESULT =
            method(dlg, 20);

        set_types(dlg, 1, filters.as_ptr());
        let mut opts = 0u32;
        get_opts(dlg, &mut opts);
        set_opts(
            dlg,
            opts | FOS_FORCEFILESYSTEM | FOS_FILEMUSTEXIST | FOS_PATHMUSTEXIST,
        );
        set_title(dlg, title.as_ptr());
        // 用户取消时返回 HRESULT_FROM_WIN32(ERROR_CANCELLED)
        ok(show(dlg, owner.unwrap_or(std::ptr::null_mut())))?;

        let mut item: Unknown = std::ptr::null_mut();
        ok(get_result(dlg, &mut item))?;
        // IShellItem::GetDisplayName 在 5
        let display: unsafe extern "system" fn(Unknown, i32, *mut PWSTR) -> HRESULT =
            method(item, 5);
        let mut s: PWSTR = std::ptr::null_mut();
        let got = ok(display(item, SIGDN_FILESYSPATH, &mut s));
        release(item);
        got?;
        if s.is_null() {
            return None;
        }
        let len = (0..).take_while(|&i| *s.add(i) != 0).count();
        let path = OsString::from_wide(std::slice::from_raw_parts(s, len));
        CoTaskMemFree(s.cast::<c_void>().cast_const());
        Some(PathBuf::from(path))
    }
}
