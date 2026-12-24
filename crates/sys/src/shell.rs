//! Desktop integration for the UI: app names and icons, UAC elevation, start with
//! Windows, single instance and the work area next to the taskbar.

use std::ffi::c_void;
use std::io;
use std::mem::{size_of, zeroed};
use std::path::Path;
use std::ptr;

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, ERROR_SUCCESS, HANDLE, POINT, RECT,
};
use windows_sys::Win32::Graphics::Gdi::{
    DeleteObject, GetDC, GetDIBits, ReleaseDC, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
};
use windows_sys::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTOPRIMARY};
use windows_sys::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};
use windows_sys::Win32::System::Registry::{
    RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetExitCodeProcess, SetEvent, WaitForSingleObject, INFINITE,
};
use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows_sys::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, GetIconInfo, PrivateExtractIconsW, SystemParametersInfoW, ICONINFO,
    SPI_GETWORKAREA, SW_HIDE,
};

use crate::util::{from_wide_ptr, to_wide, win32_err};

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// The name a user knows the program by ("Mozilla Firefox" rather than firefox.exe),
/// from the exe's version resource.
pub fn file_description(path: &str) -> Option<String> {
    let path = to_wide(path);
    let size = unsafe { GetFileVersionInfoSizeW(path.as_ptr(), ptr::null_mut()) };
    if size == 0 {
        return None;
    }
    let mut data = vec![0u8; size as usize];
    if unsafe { GetFileVersionInfoW(path.as_ptr(), 0, size, data.as_mut_ptr().cast()) } == 0 {
        return None;
    }
    let query = |name: &str| {
        let mut value: *mut c_void = ptr::null_mut();
        let mut len = 0u32;
        let name = to_wide(name);
        let ok =
            unsafe { VerQueryValueW(data.as_ptr().cast(), name.as_ptr(), &mut value, &mut len) };
        (ok != 0 && len > 0 && !value.is_null()).then_some((value, len))
    };
    // The first (language, code page) pair says where the strings are stored.
    let (value, len) = query(r"\VarFileInfo\Translation")?;
    if len < 4 {
        return None;
    }
    let [lang, codepage] = unsafe { *(value as *const [u16; 2]) };
    let (text, _) = query(&format!(
        r"\StringFileInfo\{lang:04x}{codepage:04x}\FileDescription"
    ))?;
    let text = unsafe { from_wide_ptr(text as *const u16) };
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// RGBA pixels of a square icon.
pub struct Icon {
    pub size: u32,
    pub rgba: Vec<u8>,
}

/// The exe's own icon, `size` pixels wide.
pub fn exe_icon(path: &str, size: u32) -> Option<Icon> {
    let path = to_wide(path);
    let mut icon = ptr::null_mut();
    let found = unsafe {
        PrivateExtractIconsW(
            path.as_ptr(),
            0,
            size as i32,
            size as i32,
            &mut icon,
            ptr::null_mut(),
            1,
            0,
        )
    };
    if found == 0 || found == u32::MAX || icon.is_null() {
        return None;
    }
    let mut info: ICONINFO = unsafe { zeroed() };
    let ok = unsafe { GetIconInfo(icon, &mut info) };
    unsafe { DestroyIcon(icon) };
    if ok == 0 {
        return None;
    }

    let mut header: BITMAPINFO = unsafe { zeroed() };
    header.bmiHeader = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: size as i32,
        biHeight: -(size as i32), // top-down
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB,
        ..unsafe { zeroed() }
    };
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let lines = unsafe {
        let dc = GetDC(ptr::null_mut());
        let lines = GetDIBits(
            dc,
            info.hbmColor,
            0,
            size,
            rgba.as_mut_ptr().cast(),
            &mut header,
            DIB_RGB_COLORS,
        );
        ReleaseDC(ptr::null_mut(), dc);
        DeleteObject(info.hbmColor);
        DeleteObject(info.hbmMask);
        lines
    };
    if lines == 0 {
        return None;
    }
    // Icons without an alpha channel come back fully transparent.
    let opaque = rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 0);
    for px in rgba.as_chunks_mut::<4>().0 {
        px.swap(0, 2); // BGRA -> RGBA
        if opaque {
            px[3] = 255;
        }
    }
    Some(Icon { size, rgba })
}

/// Runs `exe args` as administrator (UAC prompt) without a console window and
/// waits for it. Returns its exit code, or an error if the user declined.
pub fn run_elevated(exe: &Path, args: &str) -> io::Result<u32> {
    let verb = to_wide("runas");
    let file = to_wide(&exe.to_string_lossy());
    let args = to_wide(args);
    let mut info: SHELLEXECUTEINFOW = unsafe { zeroed() };
    info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.lpParameters = args.as_ptr();
    info.nShow = SW_HIDE;
    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut code = 1;
    unsafe {
        WaitForSingleObject(info.hProcess, INFINITE);
        GetExitCodeProcess(info.hProcess, &mut code);
        CloseHandle(info.hProcess);
    }
    Ok(code)
}

/// Is `name` registered to start when the user signs in?
pub fn starts_with_windows(name: &str) -> bool {
    let (key, name) = (to_wide(RUN_KEY), to_wide(name));
    let ret = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
        )
    };
    ret == ERROR_SUCCESS
}

/// `command: None` stops starting `name` with Windows.
pub fn set_starts_with_windows(name: &str, command: Option<&str>) -> io::Result<()> {
    let (key, name) = (to_wide(RUN_KEY), to_wide(name));
    let ret = match command {
        Some(command) => {
            let command = to_wide(command);
            unsafe {
                RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    key.as_ptr(),
                    name.as_ptr(),
                    REG_SZ,
                    command.as_ptr().cast(),
                    (command.len() * 2) as u32,
                )
            }
        }
        None => unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr()) },
    };
    if ret == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(win32_err(ret))
    }
}

/// Bottom right corner of the primary screen without the taskbar, in pixels, and
/// that screen's scale factor (1.25 for 125%).
pub fn work_area_corner() -> Option<(i32, i32, f32)> {
    let mut r: RECT = unsafe { zeroed() };
    let ok =
        unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut r as *mut RECT as *mut c_void, 0) };
    if ok == 0 {
        return None;
    }
    let (mut dpi, mut dpi_y) = (96, 96);
    unsafe {
        let screen = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        GetDpiForMonitor(screen, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
    }
    Some((r.right, r.bottom, dpi as f32 / 96.0))
}

/// Marks this process as the only instance; later launches wake it up instead of
/// opening a second window.
pub struct SingleInstance {
    event: HANDLE,
}

// SAFETY: an event handle may be used from any thread.
unsafe impl Send for SingleInstance {}

impl SingleInstance {
    /// `None` if another instance is already running; it has been signalled.
    pub fn acquire(name: &str) -> io::Result<Option<Self>> {
        let name = to_wide(&format!(r"Local\{name}"));
        let event = unsafe { CreateEventW(ptr::null(), 0, 0, name.as_ptr()) };
        let already_running = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        let this = Self { event };
        if already_running {
            unsafe { SetEvent(event) };
            return Ok(None);
        }
        Ok(Some(this))
    }

    /// Blocks until the program is launched again.
    pub fn wait_for_launch(&self) {
        unsafe { WaitForSingleObject(self.event, INFINITE) };
    }
}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.event) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_name_and_icon_of_a_system_exe() {
        let path = r"C:\Windows\explorer.exe";
        assert!(file_description(path).is_some_and(|d| !d.is_empty()));
        let icon = exe_icon(path, 48).expect("explorer.exe has an icon");
        assert_eq!(icon.rgba.len(), 48 * 48 * 4);
        assert!(icon.rgba.as_chunks::<4>().0.iter().any(|px| px[3] > 0));
        assert!(exe_icon(r"C:\does\not\exist.exe", 48).is_none());
    }

    #[test]
    fn second_instance_wakes_the_first() {
        let name = format!("app-router-test-{}", std::process::id());
        let first = SingleInstance::acquire(&name).unwrap().unwrap();
        assert!(SingleInstance::acquire(&name).unwrap().is_none());
        first.wait_for_launch(); // returns at once: the second launch signalled it
    }
}
