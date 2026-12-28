//! 构建脚本：把构建时的 git 提交烘焙进内核二进制，供 `/health` 身份字段上报。
//!
//! GUI 侧通过 `proxy_kernel_identity` 拿到同一份提交哈希，与内核 `/health`
//! 返回的 `build_sha` 比对，用来识别「端口上响应的是旧版后端 / 旧内核」。
//! 兼容普通检出、worktree/submodule `.git` 文件及 `packed-refs`；
//! 无 git 环境（源码包）退化为 `unknown`，不阻断构建。

use std::path::{Path, PathBuf};
use std::process::Command;

fn resolve_git_dir(repo_root: &Path) -> Option<PathBuf> {
    let dot_git = repo_root.join(".git");
    if dot_git.is_dir() {
        return Some(dot_git);
    }
    let raw = std::fs::read_to_string(&dot_git).ok()?;
    let target = raw.trim().strip_prefix("gitdir:")?.trim();
    let path = PathBuf::from(target);
    let abs = if path.is_absolute() {
        path
    } else {
        repo_root.join(path)
    };
    abs.is_dir().then_some(abs)
}

fn git_full_sha(manifest_dir: &Path) -> String {
    let out = Command::new("git")
        .current_dir(manifest_dir)
        .args(["rev-parse", "HEAD"])
        .output();
    match out {
        Ok(o) if o.status.success() => {
            let sha = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
                sha
            } else {
                "unknown".into()
            }
        }
        _ => "unknown".into(),
    }
}

fn main() {
    let manifest_dir = PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".to_string()),
    );
    let sha = git_full_sha(&manifest_dir);
    println!("cargo:rustc-env=WORKBUDDY2API_BUILD_SHA={sha}");

    // HEAD、当前分支松散引用及 packed-refs 变化都要触发重编，避免 sha 陈旧；
    // worktree 下 .git 是文件，需先解析 gitdir 与 commondir。
    let repo_root = manifest_dir.join("../..");
    if let Some(git_dir) = resolve_git_dir(&repo_root) {
        let head_path = git_dir.join("HEAD");
        println!("cargo:rerun-if-changed={}", head_path.display());
        if let Ok(head) = std::fs::read_to_string(&head_path) {
            if let Some(reference) = head.trim().strip_prefix("ref:") {
                let reference = reference.trim();
                let ref_path = git_dir.join(reference);
                if ref_path.exists() {
                    println!("cargo:rerun-if-changed={}", ref_path.display());
                }
            }
        }
        let packed = git_dir.join("packed-refs");
        if packed.exists() {
            println!("cargo:rerun-if-changed={}", packed.display());
        }
        if let Ok(common_rel) = std::fs::read_to_string(git_dir.join("commondir")) {
            let common_dir = git_dir.join(common_rel.trim());
            let common_packed = common_dir.join("packed-refs");
            if common_packed.exists() {
                println!("cargo:rerun-if-changed={}", common_packed.display());
            }
            if let Ok(head) = std::fs::read_to_string(&head_path) {
                if let Some(reference) = head.trim().strip_prefix("ref:") {
                    let common_ref = common_dir.join(reference.trim());
                    if common_ref.exists() {
                        println!("cargo:rerun-if-changed={}", common_ref.display());
                    }
                }
            }
        }
    }
}
