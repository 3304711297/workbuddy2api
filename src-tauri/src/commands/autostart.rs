//! Windows 开机自启：通过 Win32 Registry API 在当前用户 Run 键写入/移除本程序路径。

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
};

pub(crate) const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(test)]
pub(crate) const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
pub(crate) const RUN_VALUE_NAME: &str = "WorkBuddy2API";
pub(crate) const AUTOSTART_ARG: &str = "--autostart";

/// 启动项数值：路径带引号并附 `--autostart`，防含空格路径被拆参数并支持开机静默进托盘。
pub(crate) fn run_value_for_exe(exe: &Path) -> String {
    format!("\"{}\" {AUTOSTART_ARG}", exe.display())
}

fn to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

struct RegKeyGuard(HKEY);

impl Drop for RegKeyGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: self.0 由 RegCreateKeyExW/RegOpenKeyExW 成功返回且仅在此处关闭一次。
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }
}

fn set_run_value(value: &str) -> Result<(), String> {
    let subkey = to_wide_null(OsStr::new(RUN_SUBKEY));
    let name = to_wide_null(OsStr::new(RUN_VALUE_NAME));
    let data = to_wide_null(OsStr::new(value));
    let mut hkey: HKEY = std::ptr::null_mut();
    // SAFETY: 传入的 wide 指针均为以 NUL 结尾的有效只读缓冲，hkey 在函数栈上合法可写。
    let rc = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            std::ptr::null(),
            &mut hkey,
            std::ptr::null_mut(),
        )
    };
    if rc != ERROR_SUCCESS {
        return Err(format!("打开或创建开机自启注册表键失败（Win32 错误码 {rc}）"));
    }
    let _guard = RegKeyGuard(hkey);
    let byte_len = u32::try_from(data.len().saturating_mul(std::mem::size_of::<u16>()))
        .map_err(|_| "开机自启路径过长".to_string())?;
    // SAFETY: hkey 有效，name/data 为 NUL 结尾 UTF-16 缓冲，byte_len 与实际字节数一致。
    let set_rc = unsafe {
        RegSetValueExW(
            hkey,
            name.as_ptr(),
            0,
            REG_SZ,
            data.as_ptr().cast::<u8>(),
            byte_len,
        )
    };
    if set_rc != ERROR_SUCCESS {
        return Err(format!("写入开机自启注册表项失败（Win32 错误码 {set_rc}）"));
    }
    Ok(())
}

fn delete_run_value() -> Result<(), String> {
    let subkey = to_wide_null(OsStr::new(RUN_SUBKEY));
    let name = to_wide_null(OsStr::new(RUN_VALUE_NAME));
    let mut hkey: HKEY = std::ptr::null_mut();
    // SAFETY: 传入的 wide 指针均为以 NUL 结尾的有效只读缓冲，hkey 在函数栈上合法可写。
    let rc = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_SET_VALUE, &mut hkey) };
    if rc == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    if rc != ERROR_SUCCESS {
        return Err(format!("打开开机自启注册表键失败（Win32 错误码 {rc}）"));
    }
    let _guard = RegKeyGuard(hkey);
    // SAFETY: hkey 有效，name 为以 NUL 结尾的 UTF-16 值名。
    let del_rc = unsafe { RegDeleteValueW(hkey, name.as_ptr()) };
    if del_rc == ERROR_SUCCESS || del_rc == ERROR_FILE_NOT_FOUND {
        Ok(())
    } else {
        Err(format!("移除开机自启注册表项失败（Win32 错误码 {del_rc}）"))
    }
}

/// 按开关同步当前用户开机自启启动项（幂等）。
/// - 开启：仅正式构建允许写入 `HKCU\...\Run\WorkBuddy2API = "<当前 exe>" --autostart`；
/// - 关闭：移除该值；仅 `ERROR_FILE_NOT_FOUND` 视为已移除，其余错误严格 fail-closed 返回 Err。
pub fn apply_start_on_boot(enabled: bool) -> Result<(), String> {
    if enabled {
        if cfg!(debug_assertions) {
            return Err("开发调试构建（debug）不允许写入开机自启启动项，请使用 Release 安装包".to_string());
        }
        let exe = std::env::current_exe().map_err(|e| format!("获取当前程序路径失败: {e}"))?;
        let value = run_value_for_exe(&exe);
        set_run_value(&value)
    } else {
        delete_run_value()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_value_quotes_exe_path_for_spaces_and_passes_autostart_arg() {
        let p = Path::new(r"C:\Program Files\WorkBuddy2API\workbuddy2api.exe");
        assert_eq!(
            run_value_for_exe(p),
            "\"C:\\Program Files\\WorkBuddy2API\\workbuddy2api.exe\" --autostart"
        );
    }

    #[test]
    fn run_key_and_value_name_are_stable_contract() {
        assert_eq!(
            RUN_KEY,
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run"
        );
        assert_eq!(RUN_KEY, format!(r"HKCU\{RUN_SUBKEY}"));
        assert_eq!(RUN_VALUE_NAME, "WorkBuddy2API");
    }

    #[cfg(debug_assertions)]
    #[test]
    fn debug_build_refuses_to_enable_start_on_boot() {
        let err = apply_start_on_boot(true).unwrap_err();
        assert!(err.contains("debug"), "unexpected error: {err}");
    }
}
