//! Shared domain types, constants, BOM-safe filesystem helpers, and config models
//! for WorkBuddy2API sidecar and desktop host.

#![forbid(unsafe_code)]

pub mod accounts;
pub mod config;
pub mod fs_util;
pub mod models;
pub mod usage;

pub use accounts::{
    has_invalid_reason, is_account_session_eligible, is_intl_domain, is_session_disabled,
    upstream_base_for, AccountsState, UPSTREAM_BASE_CN, UPSTREAM_BASE_INTL,
};
pub use config::{AppConfig, CloseAction};
pub use fs_util::{
    acquire_cross_process_file_lock, atomic_write_file, atomic_write_secret_file,
    cross_process_lock_path, env_compat_host, env_compat_sidecar, env_nonempty, local_app_dir,
    local_appdata, read_text_strip_bom, strip_leading_bom, user_home, CrossProcessFileLock,
};
pub use models::{
    normalize_model_name, DEFAULT_MODELS, GPT_FALLBACK_MAP, GPT_PREMARKED, MODEL_MAP,
    PASSTHROUGH_BODY_KEYS,
};
pub use usage::{is_credit_unit, SnapshotRecord, UsageRecord};
