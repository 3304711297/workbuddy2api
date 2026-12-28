//! 构建脚本：把构建时的 git 提交烘焙进内核二进制，供 `/health` 身份字段上报。
//!
//! GUI 侧通过 `proxy_kernel_identity` 拿到同一份提交哈希，与内核 `/health`
//! 返回的 `build_sha` 比对，用来识别「端口上响应的是旧版后端 / 旧内核」。
//! 无 git 环境（源码包）退化为 `unknown`，不阻断构建。

use std::path::PathBuf;
use std::process::Command;

fn git_full_sha(manifest_dir: &std::path::Path) -> String {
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

    // HEAD 变化（切分支）与分支引用变化（新提交）都要触发重编，避免 sha 陈旧
    let head_path = manifest_dir.join("../../.git/HEAD");
    println!("cargo:rerun-if-changed=../../.git/HEAD");
    if let Ok(head) = std::fs::read_to_string(&head_path) {
        if let Some(reference) = head.trim().strip_prefix("ref:") {
            let reference = reference.trim();
            println!("cargo:rerun-if-changed=../../.git/{reference}");
        }
    }
}
