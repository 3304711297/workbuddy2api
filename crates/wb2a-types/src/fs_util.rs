//! BOM-tolerant reads, atomic writes, and cross-platform path/env helpers.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Strip a single leading UTF-8 BOM (`\u{feff}`), leaving clean text untouched.
pub fn strip_leading_bom(raw: &str) -> &str {
    raw.strip_prefix('\u{feff}').unwrap_or(raw)
}

/// Read a UTF-8 text file and strip one leading UTF-8 BOM if present.
pub fn read_text_strip_bom(path: &Path) -> std::io::Result<String> {
    let raw = std::fs::read_to_string(path)?;
    Ok(strip_leading_bom(&raw).to_owned())
}

/// Atomically replace `target` via `<name>.<pid>.<seq>.tmp` + `sync_all` + `rename`.
pub fn atomic_write_file(target: &Path, content: &str) -> std::io::Result<()> {
    if let Some(parent) = target.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = target.with_file_name(format!("{file_name}.{}.{seq}.tmp", std::process::id()));

    let write_res = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp_path)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = std::fs::rename(&tmp_path, target) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

/// Read an environment variable, returning `None` when unset or empty.
pub fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

/// Read `WORKBUDDY2API_<suffix>` falling back to `CODEBUDDY2OPENAI_<suffix>` (kernel convention).
pub fn env_compat_sidecar(suffix: &str) -> Option<String> {
    env_nonempty(&format!("WORKBUDDY2API_{suffix}"))
        .or_else(|| env_nonempty(&format!("CODEBUDDY2OPENAI_{suffix}")))
}

/// Read `WORKBUDDY2API_<suffix>` falling back to `C2O_<suffix>` (desktop host convention).
pub fn env_compat_host(suffix: &str) -> Option<String> {
    env_nonempty(&format!("WORKBUDDY2API_{suffix}"))
        .or_else(|| env_nonempty(&format!("C2O_{suffix}")))
}

/// Resolve `%LOCALAPPDATA%` with `USERPROFILE` and `dirs::data_local_dir` fallbacks.
pub fn local_appdata() -> PathBuf {
    if let Some(v) = env_nonempty("LOCALAPPDATA") {
        return PathBuf::from(v);
    }
    if let Some(home) = env_nonempty("USERPROFILE") {
        return Path::new(&home).join("AppData").join("Local");
    }
    dirs::data_local_dir().unwrap_or_else(std::env::temp_dir)
}

/// Resolve user home directory with `USERPROFILE` / `HOME` / `dirs::home_dir` fallbacks.
pub fn user_home() -> PathBuf {
    env_nonempty("USERPROFILE")
        .or_else(|| env_nonempty("HOME"))
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default())
}

/// Resolve `%LOCALAPPDATA%/workbuddy2api`, migrating legacy `codebuddy2openai` if needed.
pub fn local_app_dir() -> PathBuf {
    let base = local_appdata();
    let dir = base.join("workbuddy2api");
    if !dir.exists() {
        let legacy = base.join("codebuddy2openai");
        if legacy.exists() {
            let _ = std::fs::create_dir_all(&dir);
            if let Ok(entries) = std::fs::read_dir(&legacy) {
                for entry in entries.flatten() {
                    let dest = dir.join(entry.file_name());
                    if !dest.exists() {
                        let _ = std::fs::copy(entry.path(), dest);
                    }
                }
            }
            return dir;
        }
    }
    let _ = std::fs::create_dir_all(&dir);
    dir
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_leading_bom_strips_only_one_bom() {
        assert_eq!(strip_leading_bom("\u{feff}{\"a\":1}"), "{\"a\":1}");
        assert_eq!(strip_leading_bom("{\"a\":1}"), "{\"a\":1}");
        assert_eq!(strip_leading_bom("\u{feff}\u{feff}x"), "\u{feff}x");
    }

    #[test]
    fn read_text_strip_bom_handles_bom_and_clean_files() {
        let dir = std::env::temp_dir().join(format!("wb2a_types_bom_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let bom_path = dir.join("bom.json");
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(br#"{"port":8787}"#);
        std::fs::write(&bom_path, bytes).unwrap();
        assert_eq!(read_text_strip_bom(&bom_path).unwrap(), r#"{"port":8787}"#);

        let clean_path = dir.join("clean.json");
        std::fs::write(&clean_path, r#"{"port":8787}"#).unwrap();
        assert_eq!(read_text_strip_bom(&clean_path).unwrap(), r#"{"port":8787}"#);

        assert!(read_text_strip_bom(&dir.join("missing.json")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_write_file_writes_overwrites_and_cleans_tmp() {
        let dir = std::env::temp_dir().join(format!("wb2a_types_atomic_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("settings.json");

        atomic_write_file(&target, "{\"v\":1}").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "{\"v\":1}");

        atomic_write_file(&target, "{\"v\":2}").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "{\"v\":2}");

        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
