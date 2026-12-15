//! BOM-tolerant reads, atomic writes, cross-process locking, and path/env helpers.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, LazyLock, Mutex};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
static IN_PROCESS_FILE_LOCKS: LazyLock<(Mutex<HashSet<PathBuf>>, Condvar)> =
    LazyLock::new(|| (Mutex::new(HashSet::new()), Condvar::new()));

/// Return the canonical sidecar lockfile path (`<target>.lock`) used for cross-process exclusion.
pub fn cross_process_lock_path(target: &Path) -> PathBuf {
    let mut os = target.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

struct InProcessLockSlot {
    key: PathBuf,
}

impl Drop for InProcessLockSlot {
    fn drop(&mut self) {
        let (lock, cvar) = &*IN_PROCESS_FILE_LOCKS;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&self.key);
        cvar.notify_all();
    }
}

/// Exclusive cross-process and cross-thread advisory lock on `<target>.lock`.
///
/// Releases the OS file lock before waking any queued in-process threads.
pub struct CrossProcessFileLock {
    file: Option<File>,
    _slot: Option<InProcessLockSlot>,
}

impl Drop for CrossProcessFileLock {
    fn drop(&mut self) {
        // Close the OS handle first so waiting threads/processes observe an unlocked file immediately.
        let _ = self.file.take();
        let _ = self._slot.take();
    }
}

fn canonical_lock_key(lock_path: &Path) -> PathBuf {
    let parent = lock_path.parent().filter(|p| !p.as_os_str().is_empty());
    let file_name = lock_path.file_name();
    match (parent, file_name) {
        (Some(p), Some(name)) => std::fs::canonicalize(p)
            .map(|cp| cp.join(name))
            .unwrap_or_else(|_| lock_path.to_path_buf()),
        _ => lock_path.to_path_buf(),
    }
}

/// Acquire an exclusive cross-process (and in-process) lock on `<target>.lock`.
pub fn acquire_cross_process_file_lock(target: &Path) -> std::io::Result<CrossProcessFileLock> {
    let lock_path = cross_process_lock_path(target);
    if let Some(parent) = lock_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let key = canonical_lock_key(&lock_path);
    let slot = {
        let (lock, cvar) = &*IN_PROCESS_FILE_LOCKS;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        while guard.contains(&key) {
            guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        guard.insert(key.clone());
        InProcessLockSlot { key }
    };

    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(&lock_path)?;
    file.lock()?;
    Ok(CrossProcessFileLock {
        file: Some(file),
        _slot: Some(slot),
    })
}

/// Strip a single leading UTF-8 BOM (`\u{feff}`), leaving clean text untouched.
pub fn strip_leading_bom(raw: &str) -> &str {
    raw.strip_prefix('\u{feff}').unwrap_or(raw)
}

/// Read a UTF-8 text file and strip one leading UTF-8 BOM if present.
pub fn read_text_strip_bom(path: &Path) -> std::io::Result<String> {
    let raw = std::fs::read_to_string(path)?;
    Ok(strip_leading_bom(&raw).to_owned())
}

fn atomic_write_impl(target: &Path, content: &str, secret_mode: bool) -> std::io::Result<()> {
    if let Some(parent) = target.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let pid = std::process::id();

    let (mut file, tmp_path) = {
        let mut attempts = 0usize;
        loop {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = target.with_file_name(format!("{file_name}.{pid}.{seq}.tmp"));
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            if secret_mode {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match opts.open(&candidate) {
                Ok(f) => break (f, candidate),
                Err(e) if e.kind() == ErrorKind::AlreadyExists && attempts < 16 => {
                    attempts += 1;
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
    };

    #[cfg(not(unix))]
    let _ = secret_mode;

    let write_res = (|| -> std::io::Result<()> {
        #[cfg(unix)]
        if secret_mode {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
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

/// Atomically replace `target` via `<name>.<pid>.<seq>.tmp` + `sync_all` + `rename`.
pub fn atomic_write_file(target: &Path, content: &str) -> std::io::Result<()> {
    atomic_write_impl(target, content, false)
}

/// Atomically write sensitive data, restricting permissions to `0o600` on Unix.
pub fn atomic_write_secret_file(target: &Path, content: &str) -> std::io::Result<()> {
    atomic_write_impl(target, content, true)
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

    #[test]
    fn atomic_write_secret_file_writes_overwrites_and_restricts_unix_mode() {
        let dir = std::env::temp_dir().join(format!("wb2a_types_secret_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("accounts.json");

        atomic_write_secret_file(&target, "{\"secret\":\"a\"}").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "{\"secret\":\"a\"}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "secret file should have mode 0o600");
        }

        atomic_write_secret_file(&target, "{\"secret\":\"b\"}").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "{\"secret\":\"b\"}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "overwritten secret file should preserve mode 0o600");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cross_process_file_lock_blocks_second_process_and_threads() {
        if let Ok(probe_lock) = std::env::var("WB2A_FS_LOCK_PROBE") {
            let f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&probe_lock)
                .expect("probe open lock file");
            match f.try_lock() {
                Ok(()) => std::process::exit(0),
                Err(std::fs::TryLockError::WouldBlock) => std::process::exit(42),
                Err(e) => panic!("unexpected try_lock err: {e}"),
            }
        }

        let dir = std::env::temp_dir().join(format!("wb2a_types_flock_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("accounts.json");
        let lock_path = cross_process_lock_path(&target);

        let guard = acquire_cross_process_file_lock(&target).unwrap();
        let exe = std::env::current_exe().unwrap();
        let blocked = std::process::Command::new(&exe)
            .args(["--exact", "fs_util::tests::cross_process_file_lock_blocks_second_process_and_threads"])
            .env("WB2A_FS_LOCK_PROBE", &lock_path)
            .status()
            .unwrap();
        assert_eq!(
            blocked.code(),
            Some(42),
            "separate OS process must observe WouldBlock while lock guard is held"
        );
        drop(guard);

        let released = std::process::Command::new(&exe)
            .args(["--exact", "fs_util::tests::cross_process_file_lock_blocks_second_process_and_threads"])
            .env("WB2A_FS_LOCK_PROBE", &lock_path)
            .status()
            .unwrap();
        assert_eq!(
            released.code(),
            Some(0),
            "separate OS process must acquire lock once guard is dropped"
        );

        let counter_path = dir.join("counter.txt");
        std::fs::write(&counter_path, "0").unwrap();
        let mut handles = Vec::new();
        for _ in 0..4 {
            let t = target.clone();
            let c = counter_path.clone();
            handles.push(std::thread::spawn(move || {
                for _ in 0..5 {
                    let _g = acquire_cross_process_file_lock(&t).unwrap();
                    let cur: usize = std::fs::read_to_string(&c).unwrap().trim().parse().unwrap();
                    std::fs::write(&c, (cur + 1).to_string()).unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(std::fs::read_to_string(&counter_path).unwrap().trim(), "20");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
