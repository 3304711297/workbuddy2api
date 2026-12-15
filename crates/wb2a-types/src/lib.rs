//! Shared domain types, constants, BOM-safe filesystem helpers, and config models
//! for WorkBuddy2API sidecar and desktop host.

#![forbid(unsafe_code)]

pub mod accounts;
pub mod config;
pub mod fs_util;
pub mod models;
pub mod usage;

pub use accounts::{is_intl_domain, upstream_base_for, AccountsState, UPSTREAM_BASE_CN, UPSTREAM_BASE_INTL};
pub use config::{AppConfig, CloseAction};
pub use fs_util::{
    atomic_write_file, env_compat_host, env_compat_sidecar, env_nonempty, local_app_dir,
    local_appdata, read_text_strip_bom, strip_leading_bom, user_home,
};
pub use models::{
    normalize_model_name, DEFAULT_MODELS, GPT_FALLBACK_MAP, GPT_PREMARKED, MODEL_MAP,
    PASSTHROUGH_BODY_KEYS,
};
pub use usage::{SnapshotRecord, UsageRecord};
