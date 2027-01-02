//! Application settings schema (`settings.json`) compatible with legacy desktop configs.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Window close action setting.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum CloseAction {
    Quit,
    #[default]
    HideToTray,
}

/// Persistent desktop and sidecar configuration stored in `%LOCALAPPDATA%/workbuddy2api/settings.json`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub struct AppConfig {
    #[serde(default)]
    pub close_action: CloseAction,
    #[serde(default)]
    pub auto_start_proxy: bool,
    #[serde(default)]
    pub show_debug_console: bool,
    #[serde(default = "default_proxy_port")]
    pub port: u16,
    #[serde(default = "default_desensitize")]
    pub desensitize: bool,
    #[serde(default = "default_rotate_mode")]
    pub rotate_mode: String,
    #[serde(default = "default_rotate_count")]
    pub rotate_count: u32,
    #[serde(default = "default_model_list_mode")]
    pub model_list_mode: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default = "default_log_level")]
    pub log_level: String,
    #[serde(default)]
    pub log_payloads: bool,
    #[serde(default = "default_listen_host")]
    pub listen_host: String,
    #[serde(default = "default_snapshots")]
    pub snapshots: bool,
    #[serde(default = "default_snapshots_keep")]
    pub snapshots_keep: u32,
    #[serde(default)]
    pub device_token_intl: bool,
    #[serde(default)]
    pub session_heartbeat: bool,
    #[serde(default)]
    pub deepseek_pad_system: bool,
    /// 按区域持久化严格锁定账号（键为 "cn" / "global"，值为 UID；启用后不换号）
    #[serde(default)]
    pub pinned_accounts: BTreeMap<String, String>,
    /// 每日 Token 总量护栏（0 = 不限制；达到上限后至本地次日 0 点返回 429 daily_quota_exhausted）
    #[serde(default)]
    pub daily_token_limit: u64,
    /// 保留积分护栏（0 = 不限制；已明确查询到余额 <= 该值时排除出自动调度）
    #[serde(default)]
    pub reserve_credits: u64,
}

fn default_proxy_port() -> u16 {
    8787
}
fn default_desensitize() -> bool {
    true
}
fn default_rotate_mode() -> String {
    "off".to_string()
}
fn default_rotate_count() -> u32 {
    1
}
fn default_model_list_mode() -> String {
    "all".to_string()
}
fn default_log_level() -> String {
    "info".to_string()
}
fn default_listen_host() -> String {
    "127.0.0.1".to_string()
}
fn default_snapshots() -> bool {
    true
}
fn default_snapshots_keep() -> u32 {
    200
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            close_action: CloseAction::HideToTray,
            auto_start_proxy: false,
            show_debug_console: false,
            port: default_proxy_port(),
            desensitize: default_desensitize(),
            rotate_mode: default_rotate_mode(),
            rotate_count: default_rotate_count(),
            model_list_mode: default_model_list_mode(),
            api_key: String::new(),
            log_level: default_log_level(),
            log_payloads: false,
            listen_host: default_listen_host(),
            snapshots: default_snapshots(),
            snapshots_keep: default_snapshots_keep(),
            device_token_intl: false,
            session_heartbeat: false,
            deepseek_pad_system: false,
            pinned_accounts: BTreeMap::new(),
            daily_token_limit: 0,
            reserve_credits: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_settings_json_without_new_fields_deserializes_with_safe_defaults() {
        let legacy = r#"{"close_action":"hide_to_tray","auto_start_proxy":false,"show_debug_console":false}"#;
        let cfg: AppConfig = serde_json::from_str(legacy).unwrap();
        assert_eq!(cfg.port, 8787);
        assert!(cfg.desensitize);
        assert_eq!(cfg.rotate_mode, "off");
        assert_eq!(cfg.rotate_count, 1);
        assert_eq!(cfg.model_list_mode, "all");
        assert_eq!(cfg.api_key, "");
        assert_eq!(cfg.log_level, "info");
        assert!(!cfg.log_payloads);
        assert_eq!(cfg.listen_host, "127.0.0.1");
        assert!(cfg.snapshots);
        assert_eq!(cfg.snapshots_keep, 200);
        assert!(!cfg.deepseek_pad_system);
    }

    #[test]
    fn app_config_ignores_legacy_kernel_engine_field_in_settings_json() {
        let with_legacy_engine = r#"{"close_action":"hide_to_tray","auto_start_proxy":false,"show_debug_console":false,"kernel_engine":"python","port":9090}"#;
        let cfg: AppConfig = serde_json::from_str(with_legacy_engine).unwrap();
        assert_eq!(cfg.port, 9090);
        assert_eq!(cfg.close_action, CloseAction::HideToTray);
    }

    #[test]
    fn app_config_default_matches_safe_loopback_defaults() {
        let cfg = AppConfig::default();
        assert_eq!(cfg.listen_host, "127.0.0.1");
        assert_eq!(cfg.port, 8787);
        assert_eq!(cfg.close_action, CloseAction::HideToTray);
    }
}
