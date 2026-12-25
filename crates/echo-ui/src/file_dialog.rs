//! 系统「打开」对话框（IFileOpenDialog）：导入选择 JSON，导出选择目录。
//!
//! 与 `pages/report/export.rs` 一样手写少量 COM vtable 调用（windows-sys 没有方法封装）。

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, CoUninitialize,
};
use windows_sys::Win32::UI::Shell::{
    FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, FileOpenDialog,
    SIGDN_FILESYSPATH,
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

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: 仅在本线程 CoInitializeEx 成功后构造，S_FALSE 也需要配对。
        unsafe { CoUninitialize() };
    }
}

struct Interface(Unknown);
impl Drop for Interface {
    fn drop(&mut self) {
        // SAFETY: 接管一个成功返回的非空 COM 接口引用。
        unsafe { release(self.0) };
    }
}

struct TaskString(PWSTR);
impl Drop for TaskString {
    fn drop(&mut self) {
        // SAFETY: GetDisplayName 返回的缓冲区由 COM 分配。
        unsafe { CoTaskMemFree(self.0.cast()) };
    }
}

fn check(hr: HRESULT) -> Result<(), String> {
    if hr < 0 {
        return Err(format!("系统文件对话框出错（0x{hr:08X}）"));
    }
    Ok(())
}

fn shown(hr: HRESULT) -> Result<bool, String> {
    // HRESULT_FROM_WIN32(ERROR_CANCELLED)，仅 Show 的这个返回值表示用户取消。
    if hr == 0x800704C7u32 as i32 {
        return Ok(false);
    }
    check(hr)?;
    Ok(true)
}

#[derive(Clone, Copy)]
pub enum Pick {
    Json,
    Folder,
}

pub fn choose(owner: Option<HWND>, pick: Pick) -> Result<Option<PathBuf>, String> {
    // SAFETY: 在界面线程上初始化 STA。对话框及子对象先释放，再反初始化 COM。
    unsafe {
        check(CoInitializeEx(
            std::ptr::null(),
            COINIT_APARTMENTTHREADED as u32,
        ))?;
        let _apartment = Apartment;
        let mut dlg: Unknown = std::ptr::null_mut();
        check(CoCreateInstance(
            &FileOpenDialog,
            std::ptr::null_mut(),
            CLSCTX_INPROC_SERVER,
            &IID_IFILEOPENDIALOG,
            (&raw mut dlg).cast(),
        ))?;
        if dlg.is_null() {
            return Err("未能创建系统文件对话框".into());
        }
        let dlg = Interface(dlg);
        run_dialog(dlg.0, owner, pick)
    }
}

/// # Safety
/// `dlg` 是有效的 IFileOpenDialog。
unsafe fn run_dialog(
    dlg: Unknown,
    owner: Option<HWND>,
    pick: Pick,
) -> Result<Option<PathBuf>, String> {
    let (json_name, json_spec, title) = (
        wide("Echo 导出 JSON"),
        wide("*.json"),
        wide(match pick {
            Pick::Json => "选择 Echo 导出的 echo-export.json",
            Pick::Folder => "选择导出位置",
        }),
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

        let required = match pick {
            Pick::Json => {
                check(set_types(dlg, 1, filters.as_ptr()))?;
                FOS_FILEMUSTEXIST
            }
            Pick::Folder => FOS_PICKFOLDERS,
        };
        let mut opts = 0u32;
        check(get_opts(dlg, &mut opts))?;
        check(set_opts(
            dlg,
            opts | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST | required,
        ))?;
        check(set_title(dlg, title.as_ptr()))?;
        if !shown(show(dlg, owner.unwrap_or(std::ptr::null_mut())))? {
            return Ok(None);
        }

        let mut item: Unknown = std::ptr::null_mut();
        check(get_result(dlg, &mut item))?;
        if item.is_null() {
            return Err("对话框没有返回所选项目".into());
        }
        let item = Interface(item);
        // IShellItem::GetDisplayName 在 5
        let display: unsafe extern "system" fn(Unknown, i32, *mut PWSTR) -> HRESULT =
            method(item.0, 5);
        let mut s: PWSTR = std::ptr::null_mut();
        check(display(item.0, SIGDN_FILESYSPATH, &mut s))?;
        if s.is_null() {
            return Err("未取得所选路径".into());
        }
        let s = TaskString(s);
        let len = (0..).take_while(|&i| *s.0.add(i) != 0).count();
        if len == 0 {
            return Err("所选路径为空".into());
        }
        let path = OsString::from_wide(std::slice::from_raw_parts(s.0, len));
        Ok(Some(PathBuf::from(path)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_show_cancellation_is_silent() {
        assert!(shown(0).unwrap());
        assert!(check(1).is_ok());
        let cancelled = 0x800704C7u32 as i32;
        assert!(!shown(cancelled).unwrap());
        assert!(check(cancelled).is_err());
        assert!(
            shown(0x80070005u32 as i32)
                .unwrap_err()
                .contains("80070005")
        );
    }
}
