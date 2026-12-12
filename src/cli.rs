//! Serializes standalone HID access and forwards CLI settings to a running tray.

use std::ptr::{null, null_mut};
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Threading::{
    CreateMutexW, GetCurrentThreadId, ReleaseMutex, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    FindWindowW, PeekMessageW, PostThreadMessageW, RegisterWindowMessageW, SendMessageTimeoutW, MSG,
    PM_NOREMOVE, PM_REMOVE, SMTO_ABORTIFHUNG, SMTO_BLOCK,
};

use crate::win_hid::str_to_utf16_z;

pub const WINDOW_CLASS: &str = "GProTrayHiddenWindow";

pub struct HidOwner(HANDLE);

impl HidOwner {
    pub fn acquire() -> std::io::Result<Option<Self>> {
        let name = str_to_utf16_z("Local\\GProTray_SingleInstance_Mutex");
        let handle = unsafe { CreateMutexW(null(), 0, name.as_ptr()) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let status = unsafe { WaitForSingleObject(handle, 0) };
        match status {
            WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(Some(Self(handle))),
            status => {
                let error = std::io::Error::last_os_error();
                unsafe { CloseHandle(handle) };
                if status == WAIT_TIMEOUT { Ok(None) } else { Err(error) }
            }
        }
    }
}

impl Drop for HidOwner {
    fn drop(&mut self) {
        unsafe {
            ReleaseMutex(self.0);
            CloseHandle(self.0);
        }
    }
}

#[derive(Clone, Copy)]
pub enum Setting {
    Dpi { dpi: u16, persistent: bool },
    Rate(u32),
}

impl Setting {
    fn encode(self) -> Option<usize> {
        let value = match self {
            Self::Dpi { dpi, persistent } => u64::from(dpi) * 4 + if persistent { 2 } else { 1 },
            Self::Rate(hz) => u64::from(hz) * 4 + 3,
        };
        usize::try_from(value).ok()
    }

    pub fn decode(value: usize) -> Option<Self> {
        let arg = value >> 2;
        match value & 3 {
            1 | 2 => Some(Self::Dpi {
                dpi: u16::try_from(arg).ok().filter(|&n| n != 0)?,
                persistent: value & 3 == 2,
            }),
            3 => Some(Self::Rate(u32::try_from(arg).ok()?)),
            _ => None,
        }
    }
}

pub fn setting_message() -> u32 {
    let name = str_to_utf16_z("GProTray.CliSetting.v1");
    unsafe { RegisterWindowMessageW(name.as_ptr()) }
}

pub fn reply(thread_id: u32, ok: bool) {
    let message = setting_message();
    if message != 0 {
        unsafe { PostThreadMessageW(thread_id, message, usize::from(ok), 0) };
    }
}

pub fn forward(setting: Setting) -> Result<bool, &'static str> {
    let class_name = str_to_utf16_z(WINDOW_CLASS);
    let started = Instant::now();
    let hwnd = loop {
        let hwnd = unsafe { FindWindowW(class_name.as_ptr(), null()) };
        if !hwnd.is_null() {
            break hwnd;
        }
        if started.elapsed() >= Duration::from_secs(3) {
            return Err("別の GProTray プロセスが HID を使用中です");
        }
        thread::sleep(Duration::from_millis(50));
    };
    let message = setting_message();
    let data = setting.encode().ok_or("CLI の引数が範囲外です")?;
    if message == 0 {
        return Err("CLI のメッセージを登録できません");
    }
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    let mut accepted = 0;
    unsafe {
        // Create this thread's queue before the worker can send the result.
        PeekMessageW(&mut msg, null_mut(), message, message, PM_NOREMOVE);
        if SendMessageTimeoutW(
            hwnd, message, GetCurrentThreadId() as usize, data as isize,
            SMTO_BLOCK | SMTO_ABORTIFHUNG, 5000, &mut accepted,
        ) == 0 || accepted == 0 {
            return Err("常駐アプリから CLI の受付を確認できません");
        }
    }
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(60) {
        if unsafe { PeekMessageW(&mut msg, null_mut(), message, message, PM_REMOVE) } != 0 {
            return Ok(msg.wParam != 0);
        }
        thread::sleep(Duration::from_millis(25));
    }
    Err("常駐アプリから DPI／レート変更の結果を確認できません")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_ipc_payload() {
        let value = Setting::Dpi { dpi: 1600, persistent: true }.encode().unwrap();
        assert!(matches!(Setting::decode(value), Some(Setting::Dpi { dpi: 1600, persistent: true })));
        assert!(Setting::decode(2).is_none());
        assert!(Setting::decode((usize::from(u16::MAX) + 1) * 4 + 1).is_none());
        let value = Setting::Rate(1000).encode().unwrap();
        assert!(matches!(Setting::decode(value), Some(Setting::Rate(1000))));
    }
}
