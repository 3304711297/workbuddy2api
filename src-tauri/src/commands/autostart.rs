//! Windows 开机自启：在当前用户启动项（HKCU Run）写入/移除本程序路径。

pub(crate) const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
pub(crate) const RUN_VALUE_NAME: &str = "WorkBuddy2API";

/// 启动项数值：路径带引号，防含空格路径被拆参数。
pub(crate) fn run_value_for_exe(exe: &std::path::Path) -> String {
    format!("\"{}\"", exe.display())
}

#[cfg(target_os = "windows")]
fn run_reg(args: &[&str]) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let output = Command::new("reg")
        .creation_flags(CREATE_NO_WINDOW)
        .args(args)
        .output()
        .map_err(|e| format!("调用 reg.exe 失败: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let detail = format!("{}{}", stderr.trim(), stdout.trim());
        return Err(format!(
            "reg.exe 失败（退出码 {:?}）: {detail}",
            output.status.code()
        ));
    }
    Ok(())
}

/// 按开关同步当前用户开机自启启动项（幂等）。
/// 开启：写入 `HKCU\...\Run\WorkBuddy2API = "<当前 exe>"`；
/// 关闭：移除该值（值不存在时 reg 返回非零，视为成功）。
pub fn apply_start_on_boot(enabled: bool) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        if enabled {
            let exe = std::env::current_exe()
                .map_err(|e| format!("获取当前程序路径失败: {e}"))?;
            let value = run_value_for_exe(&exe);
            run_reg(&[
                "add",
                RUN_KEY,
                "/v",
                RUN_VALUE_NAME,
                "/t",
                "REG_SZ",
                "/d",
                &value,
                "/f",
            ])
        } else {
            let _ = run_reg(&["delete", RUN_KEY, "/v", RUN_VALUE_NAME, "/f"]);
            Ok(())
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        if enabled {
            Err("仅 Windows 支持开机自启".to_string())
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_value_quotes_exe_path_for_spaces() {
        let p = std::path::Path::new(r"C:\Program Files\WorkBuddy2API\workbuddy2api.exe");
        assert_eq!(
            run_value_for_exe(p),
            "\"C:\\Program Files\\WorkBuddy2API\\workbuddy2api.exe\""
        );
    }

    #[test]
    fn run_key_and_value_name_are_stable_contract() {
        assert_eq!(
            RUN_KEY,
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run"
        );
        assert_eq!(RUN_VALUE_NAME, "WorkBuddy2API");
    }
}
