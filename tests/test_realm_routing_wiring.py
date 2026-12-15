"""锁定区域路由的接线：任何上游调用点都不许退回硬编码国内站。

这些是源码级契约，补的是「纯函数正确但某个调用点忘接线」的静默回归：
单测能跑通 helper，却未必覆盖刷新、三协议入口、流式 failover 与 Tauri 宿主命令。
"""

from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def _read(rel: str) -> str:
    return (ROOT / rel).read_text(encoding="utf-8")


def test_all_kernel_upstream_calls_are_region_aware():
    kernel_dir = ROOT / "crates" / "wb2a-kernel" / "src"
    for rs_file in sorted(kernel_dir.glob("*.rs")):
        src = rs_file.read_text(encoding="utf-8")
        assert "https://copilot.tencent.com" not in src, (
            f"{rs_file.name} 不得硬编码国内站 URL（真源仅限 wb2a-types::accounts::UPSTREAM_BASE_CN）"
        )

    # 三条上游执行引擎（主非流式收集 + 主流式 + 安全工具流式）每轮按 resolve_upstream_url 重算
    for mod in ("upstream_stream.rs", "upstream_safe.rs", "upstream_collect.rs"):
        src = _read(f"crates/wb2a-kernel/src/{mod}")
        assert "resolve_upstream_url(" in src, f"{mod} 缺少 resolve_upstream_url 区域判定"

    # auth（refresh + device token）、models、billing、rotator 均按 upstream_base_for 走国际/国内分流
    assert _read("crates/wb2a-kernel/src/auth.rs").count("upstream_base_for(") >= 2
    assert "upstream_base_for(" in _read("crates/wb2a-kernel/src/models.rs")
    assert "upstream_base_for(" in _read("crates/wb2a-kernel/src/billing.rs")
    assert "upstream_base_for(" in _read("crates/wb2a-kernel/src/rotator.rs")

    # checkin 与 outbound URL 解析均显式经 is_intl_domain 分流
    assert "is_intl_domain(" in _read("crates/wb2a-kernel/src/upstream_prep.rs")
    checkin_src = _read("crates/wb2a-kernel/src/checkin.rs")
    assert "is_intl_domain(" in checkin_src
    assert checkin_src.count("checkin_post_with_retry(") >= 3


def test_all_rust_upstream_calls_are_region_aware():
    auth = _read("src-tauri/src/commands/auth.rs")
    billing = _read("src-tauri/src/commands/billing.rs")

    # token 刷新 1 处；模型清单 + 积分查询 2 处
    assert auth.count("super::shared::upstream_base_for(auth)") == 1
    assert billing.count("super::shared::upstream_base_for(auth)") == 2
    assert 'post("https://copilot.tencent.com/' not in auth
    assert '.get("https://copilot.tencent.com/' not in billing
    assert '.post("https://copilot.tencent.com/' not in billing
