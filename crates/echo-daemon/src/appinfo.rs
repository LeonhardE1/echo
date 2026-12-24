//! 应用信息：进程 exe 路径、FileDescription、32px 图标（转 PNG）。窗口标题不读取。

use std::ffi::c_void;

use echo_core::model::NewApp;
use windows_sys::Win32::Foundation::FALSE;
use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC,
    DeleteObject, GetDIBits, GetObjectW, HBITMAP, HDC,
};
use windows_sys::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, GetLogicalDrives, QueryDosDeviceW, VerQueryValueW,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows_sys::Win32::UI::Shell::SHDefExtractIconW;
use windows_sys::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, HICON, ICONINFO};

use crate::win::{OwnedHandle, from_wide, wide};

pub const ICON_SIZE: u32 = 32;

/// 进程的完整 exe 路径。
///
/// 先走 `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)`；遇到 BattlEye / Vanguard / ACE 等
/// 反作弊驱动拦截 `OpenProcess` 时，退回无需打开进程句柄的 `NtQuerySystemInformation(SystemProcessIdInformation)`。
pub fn process_path(pid: u32) -> Option<String> {
    process_path_via_open(pid).or_else(|| process_path_via_nt(pid))
}

fn process_path_via_open(pid: u32) -> Option<String> {
    let h = OwnedHandle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid) });
    if !h.is_valid() {
        return None;
    }
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    let ok =
        unsafe { QueryFullProcessImageNameW(h.0, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len) };
    (ok != 0 && len > 0).then(|| String::from_utf16_lossy(&buf[..len as usize]))
}

const SYSTEM_PROCESS_ID_INFORMATION: u32 = 0x58;
const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004_u32 as i32;

#[repr(C)]
struct UnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *mut u16,
}

#[repr(C)]
struct SystemProcessIdInformation {
    process_id: *mut c_void,
    image_name: UnicodeString,
}

type NtQuerySystemInformationFn = unsafe extern "system" fn(u32, *mut c_void, u32, *mut u32) -> i32;

fn process_path_via_nt(pid: u32) -> Option<String> {
    let ntdll = unsafe { GetModuleHandleW(wide("ntdll.dll").as_ptr()) };
    if ntdll.is_null() {
        return None;
    }
    let proc = unsafe { GetProcAddress(ntdll, c"NtQuerySystemInformation".as_ptr().cast()) }?;
    // SAFETY: GetProcAddress 返回的符号就是 ntdll!NtQuerySystemInformation，签名与 Windows SDK 一致。
    let nt_query: NtQuerySystemInformationFn = unsafe { std::mem::transmute(proc) };

    let mut buf = vec![0u16; 512];
    let mut info = SystemProcessIdInformation {
        process_id: pid as usize as *mut c_void,
        image_name: UnicodeString {
            length: 0,
            maximum_length: (buf.len() * size_of::<u16>()) as u16,
            buffer: buf.as_mut_ptr(),
        },
    };
    let info_size = size_of::<SystemProcessIdInformation>() as u32;
    let mut status = unsafe {
        nt_query(
            SYSTEM_PROCESS_ID_INFORMATION,
            (&raw mut info).cast(),
            info_size,
            std::ptr::null_mut(),
        )
    };
    if status == STATUS_INFO_LENGTH_MISMATCH && info.image_name.maximum_length > 0 {
        let needed = (info.image_name.maximum_length as usize).div_ceil(size_of::<u16>());
        buf.resize(needed, 0);
        info.image_name.length = 0;
        info.image_name.maximum_length =
            (buf.len() * size_of::<u16>()).min(u16::MAX as usize) as u16;
        info.image_name.buffer = buf.as_mut_ptr();
        status = unsafe {
            nt_query(
                SYSTEM_PROCESS_ID_INFORMATION,
                (&raw mut info).cast(),
                info_size,
                std::ptr::null_mut(),
            )
        };
    }
    if status < 0 || info.image_name.length == 0 {
        return None;
    }
    let len = (info.image_name.length as usize / size_of::<u16>()).min(buf.len());
    let nt_path = String::from_utf16_lossy(&buf[..len]);
    Some(nt_path_to_win32(&nt_path))
}

/// 把 `\Device\HarddiskVolume3\...` 转成 `C:\...`；无法映射时保留原 NT 路径（至少能提取 exe 名）。
fn nt_path_to_win32(nt_path: &str) -> String {
    let mask = unsafe { GetLogicalDrives() };
    let mut dev_buf = [0u16; 512];
    for i in 0..26u8 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let drive = (b'A' + i) as char;
        let query = [u16::from(b'A' + i), u16::from(b':'), 0];
        let n =
            unsafe { QueryDosDeviceW(query.as_ptr(), dev_buf.as_mut_ptr(), dev_buf.len() as u32) };
        if n == 0 {
            continue;
        }
        let device = from_wide(&dev_buf[..n.min(dev_buf.len() as u32) as usize]);
        if let Some(win32) = replace_nt_prefix(nt_path, &device, drive) {
            return win32;
        }
    }
    replace_mup_prefix(nt_path).unwrap_or_else(|| nt_path.to_string())
}

fn replace_nt_prefix(nt_path: &str, device: &str, drive: char) -> Option<String> {
    if device.is_empty() || nt_path.len() < device.len() {
        return None;
    }
    let (head, tail) = nt_path.split_at_checked(device.len())?;
    if head.eq_ignore_ascii_case(device) && (tail.is_empty() || tail.starts_with('\\')) {
        Some(format!("{drive}:{tail}"))
    } else {
        None
    }
}

fn replace_mup_prefix(nt_path: &str) -> Option<String> {
    const MUP: &str = r"\Device\Mup\";
    let (head, tail) = nt_path.split_at_checked(MUP.len())?;
    head.eq_ignore_ascii_case(MUP).then(|| format!(r"\\{tail}"))
}

pub fn file_name(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

/// 第一次见到应用时登记用的信息。
pub fn describe(path: &str) -> NewApp {
    let w = wide(path);
    NewApp {
        exe_path: path.to_string(),
        exe_name: file_name(path).to_string(),
        display_name: file_description(&w),
        icon: extract_icon_png(&w),
    }
}

/// 文件版本信息里的 FileDescription，按「用户界面语言 → 文件声明的语言 → 常见兜底」的顺序查。
fn file_description(path: &[u16]) -> Option<String> {
    unsafe {
        let mut dummy = 0u32;
        let size = GetFileVersionInfoSizeW(path.as_ptr(), &mut dummy);
        if size == 0 {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        if GetFileVersionInfoW(path.as_ptr(), 0, size, buf.as_mut_ptr().cast()) == 0 {
            return None;
        }
        let block = buf.as_ptr().cast::<c_void>();

        let mut pairs: Vec<(u16, u16)> = Vec::new();
        let mut p: *mut c_void = std::ptr::null_mut();
        let mut len = 0u32;
        let key = wide(r"\VarFileInfo\Translation");
        if VerQueryValueW(block, key.as_ptr(), &mut p, &mut len) != 0 && !p.is_null() {
            let n = len as usize / 4;
            let words = std::slice::from_raw_parts(p as *const u16, n * 2);
            pairs.extend(words.chunks_exact(2).map(|w| (w[0], w[1])));
        }
        let ui = GetUserDefaultUILanguage();
        pairs.sort_by_key(|&(lang, _)| lang != ui);
        pairs.extend([
            (0x0409, 0x04B0),
            (0x0409, 0x04E4),
            (0x0804, 0x04B0),
            (0, 0x04B0),
        ]);

        for (lang, cp) in pairs {
            let key = wide(format!(
                r"\StringFileInfo\{lang:04x}{cp:04x}\FileDescription"
            ));
            let mut p: *mut c_void = std::ptr::null_mut();
            let mut len = 0u32;
            if VerQueryValueW(block, key.as_ptr(), &mut p, &mut len) != 0 && !p.is_null() && len > 0
            {
                let s = from_wide(std::slice::from_raw_parts(p as *const u16, len as usize));
                let s = s.trim();
                if !s.is_empty() {
                    return Some(s.to_string());
                }
            }
        }
        None
    }
}

/// 提取 exe 的 32px 图标并编码成 PNG。
fn extract_icon_png(path: &[u16]) -> Option<Vec<u8>> {
    let mut icon: HICON = std::ptr::null_mut();
    let size = ICON_SIZE | (ICON_SIZE << 16);
    let hr =
        unsafe { SHDefExtractIconW(path.as_ptr(), 0, 0, &mut icon, std::ptr::null_mut(), size) };
    if hr != 0 || icon.is_null() {
        return None;
    }
    let png = icon_to_png(icon);
    unsafe { DestroyIcon(icon) };
    png
}

fn icon_to_png(icon: HICON) -> Option<Vec<u8>> {
    unsafe {
        let mut ii: ICONINFO = std::mem::zeroed();
        if GetIconInfo(icon, &mut ii) == 0 {
            return None;
        }
        let result = if ii.hbmColor.is_null() {
            None
        } else {
            let dc = CreateCompatibleDC(std::ptr::null_mut());
            let r = color_with_alpha(dc, ii.hbmColor, ii.hbmMask);
            DeleteDC(dc);
            r
        };
        if !ii.hbmColor.is_null() {
            DeleteObject(ii.hbmColor);
        }
        if !ii.hbmMask.is_null() {
            DeleteObject(ii.hbmMask);
        }
        result
    }
}

/// 读出 32 位 BGRA 像素（自上而下）。
unsafe fn read_bits(dc: HDC, bmp: HBITMAP, w: i32, h: i32) -> Option<Vec<u8>> {
    let mut bmi: BITMAPINFO = unsafe { std::mem::zeroed() };
    bmi.bmiHeader = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: w,
        biHeight: -h,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB,
        ..unsafe { std::mem::zeroed() }
    };
    let mut px = vec![0u8; (w * h * 4) as usize];
    let lines = unsafe {
        GetDIBits(
            dc,
            bmp,
            0,
            h as u32,
            px.as_mut_ptr().cast(),
            &mut bmi,
            DIB_RGB_COLORS,
        )
    };
    (lines == h).then_some(px)
}

unsafe fn color_with_alpha(dc: HDC, color: HBITMAP, mask: HBITMAP) -> Option<Vec<u8>> {
    let mut bm: BITMAP = unsafe { std::mem::zeroed() };
    if unsafe {
        GetObjectW(
            color,
            size_of::<BITMAP>() as i32,
            (&mut bm as *mut BITMAP).cast(),
        )
    } == 0
    {
        return None;
    }
    let (w, h) = (bm.bmWidth, bm.bmHeight.abs());
    if !(1..=256).contains(&w) || !(1..=256).contains(&h) {
        return None;
    }
    let mut px = unsafe { read_bits(dc, color, w, h) }?;
    let has_alpha = px.chunks_exact(4).any(|p| p[3] != 0);
    if !has_alpha {
        // 老式图标：用 AND 掩码生成透明度（掩码为白 = 透明）
        let m = if mask.is_null() {
            None
        } else {
            unsafe { read_bits(dc, mask, w, h) }
        };
        for (i, p) in px.chunks_exact_mut(4).enumerate() {
            let transparent = m.as_ref().is_some_and(|m| m[i * 4] != 0);
            p[3] = if transparent { 0 } else { 255 };
        }
    }
    for p in px.chunks_exact_mut(4) {
        p.swap(0, 2); // BGRA → RGBA
    }
    crate::png::encode_rgba(w as u32, h as u32, &px)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_own_exe() {
        assert_eq!(file_name(r"C:\Windows\explorer.exe"), "explorer.exe");
        let pid = std::process::id();
        let path = process_path(pid).expect("自己的路径");
        assert!(path.to_ascii_lowercase().ends_with(".exe"));
        let notepad = r"C:\Windows\explorer.exe";
        if std::path::Path::new(notepad).exists() {
            let app = describe(notepad);
            assert_eq!(app.exe_name, "explorer.exe");
            assert!(app.display_name.is_some());
            let png = app.icon.expect("explorer 有图标");
            assert_eq!(&png[1..4], b"PNG");
            assert_eq!(&png[16..24], &[0, 0, 0, 32, 0, 0, 0, 32]);
        }
    }

    #[test]
    fn nt_fallback_resolves_own_exe_and_handles_volume_boundaries() {
        let pid = std::process::id();
        let via_open = process_path_via_open(pid).expect("OpenProcess 路径");
        let via_nt = process_path_via_nt(pid).expect("NtQuerySystemInformation 路径");
        assert!(via_nt.eq_ignore_ascii_case(&via_open));

        assert_eq!(
            replace_nt_prefix(
                r"\Device\HarddiskVolume10\Games\EFT\EscapeFromTarkov.exe",
                r"\Device\HarddiskVolume1",
                'C',
            ),
            None
        );
        assert_eq!(
            replace_nt_prefix(
                r"\Device\HarddiskVolume10\Games\EFT\EscapeFromTarkov.exe",
                r"\Device\HarddiskVolume10",
                'D',
            ),
            Some(r"D:\Games\EFT\EscapeFromTarkov.exe".into())
        );
        assert_eq!(
            replace_mup_prefix(r"\Device\Mup\nas\games\lol.exe"),
            Some(r"\\nas\games\lol.exe".into())
        );
    }
}
