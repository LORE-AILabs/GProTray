//! Windows login autostart management via HKCU\Software\Microsoft\Windows\CurrentVersion\Run.
//! Requires no administrator privileges.

use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS};
use windows_sys::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ,
};

use crate::win_hid::str_to_utf16_z;

const RUN_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const VALUE_NAME: &str = "GProTray";

pub fn current_exe_quoted() -> Result<String, String> {
    let mut buf = vec![0u16; 32768];
    let len = unsafe { GetModuleFileNameW(null_mut(), buf.as_mut_ptr(), buf.len() as u32) };
    if len == 0 || (len as usize) >= buf.len() {
        return Err("実行ファイルパスの取得に失敗しました".into());
    }
    let exe = String::from_utf16_lossy(&buf[..len as usize]);
    Ok(format!("\"{exe}\""))
}

pub fn is_enabled() -> Result<bool, String> {
    let subkey = str_to_utf16_z(RUN_SUBKEY);
    let val_name = str_to_utf16_z(VALUE_NAME);
    let mut hkey = null_mut();
    let rc = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut hkey,
        )
    };
    if rc == ERROR_FILE_NOT_FOUND {
        return Ok(false);
    }
    if rc != ERROR_SUCCESS {
        return Err(format!("レジストリ参照エラー ({rc})"));
    }

    let mut ty = 0u32;
    // A Windows path fits within 32767 UTF-16 units. Allow room for quotes and NUL.
    let mut value = vec![0u16; 32770];
    let mut size = (value.len() * 2) as u32;
    let qrc = unsafe {
        RegQueryValueExW(
            hkey,
            val_name.as_ptr(),
            null_mut(),
            &mut ty,
            value.as_mut_ptr().cast(),
            &mut size,
        )
    };
    unsafe { RegCloseKey(hkey) };

    if matches!(qrc, ERROR_FILE_NOT_FOUND | ERROR_MORE_DATA) {
        return Ok(false);
    }
    if qrc != ERROR_SUCCESS {
        return Err(format!("レジストリ値参照エラー ({qrc})"));
    }
    if ty != REG_SZ || size % 2 != 0 {
        return Ok(false);
    }
    value.truncate(size as usize / 2);
    Ok(matches_autostart(&value, &current_exe_quoted()?))
}

fn matches_autostart(value: &[u16], current: &str) -> bool {
    let value = value.strip_suffix(&[0]).unwrap_or(value);
    let Ok(command) = String::from_utf16(value) else {
        return false;
    };
    let command = command.trim();
    let unquoted = command.strip_prefix('"').and_then(|s| s.strip_suffix('"'));
    let current_path = current.trim_matches('"');
    let path = if let Some(path) = unquoted {
        path
    } else if !command.contains(char::is_whitespace) {
        command
    } else {
        return false;
    };
    path.to_lowercase() == current_path.to_lowercase()
}

pub fn set_enabled(enable: bool) -> Result<(), String> {
    let subkey = str_to_utf16_z(RUN_SUBKEY);
    let val_name = str_to_utf16_z(VALUE_NAME);
    let mut hkey = null_mut();
    let rc = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        )
    };
    if rc != ERROR_SUCCESS {
        return Err(format!("レジストリ書込オープンエラー ({rc})"));
    }

    let op_rc = if enable {
        let cmd = match current_exe_quoted() {
            Ok(c) => str_to_utf16_z(&c),
            Err(e) => {
                unsafe { RegCloseKey(hkey) };
                return Err(e);
            }
        };
        let byte_len = (cmd.len() * 2) as u32;
        unsafe {
            RegSetValueExW(
                hkey,
                val_name.as_ptr(),
                0,
                REG_SZ,
                cmd.as_ptr() as *const u8,
                byte_len,
            )
        }
    } else {
        let drc = unsafe { RegDeleteValueW(hkey, val_name.as_ptr()) };
        if drc == ERROR_FILE_NOT_FOUND {
            ERROR_SUCCESS
        } else {
            drc
        }
    };

    unsafe { RegCloseKey(hkey) };

    if op_rc != ERROR_SUCCESS {
        return Err(format!("自動起動設定の更新に失敗しました ({op_rc})"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autostart_requires_the_current_executable() {
        let exe = r#""C:\Program Files\GProTray.exe""#;
        assert!(matches_autostart(&str_to_utf16_z(exe), exe));
        assert!(matches_autostart(&str_to_utf16_z(&exe.to_lowercase()), exe));
        assert!(!matches_autostart(&str_to_utf16_z(r#""D:\GProTray.exe""#), exe));
        assert!(!matches_autostart(&str_to_utf16_z(&format!("{exe} --probe")), exe));
        assert!(!matches_autostart(&str_to_utf16_z(exe.trim_matches('"')), exe));
    }
}
