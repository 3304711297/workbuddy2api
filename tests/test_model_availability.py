"""tests/test_model_availability.py - 模型预标记三真源同步 + /v1/models 可用性感知端到端契约。

覆盖：
1. test_premarked_covers_all_gpt_fallback_keys：独立校验器（scripts/check_premarked_sync.py）
   对拍 crates/wb2a-types/src/models.rs (GPT_FALLBACK_MAP / GPT_PREMARKED) ↔ billing.rs (GPT_PREMARKED)。
2. /v1/models 清单黑盒契约（直接拉起编译后的 workbuddy2api-core 边车）：
   - all 模式全量返回并带 availability=unavailable/available（含 UTF-8 BOM settings.json）；
   - available 模式剔除不可用模型；
   - 非法 model_list_mode 回退为 all。
"""

from __future__ import annotations

import json
from pathlib import Path
import sys

from sidecar_harness import MockUpstream, SidecarProcess, write_plaintext_accounts

_REPO_ROOT = Path(__file__).resolve().parent.parent
if str(_REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(_REPO_ROOT))
from scripts.check_premarked_sync import collect_problems as _collect_premarked_problems  # noqa: E402


def _check_premarked_sync() -> int:
    """CLI 脚本的测试壳：0=同步，1=漂移（漂移明细打印到 pytest 输出）。"""
    problems = _collect_premarked_problems(
        (_REPO_ROOT / "crates" / "wb2a-types" / "src" / "models.rs").read_text(encoding="utf-8"),
        (_REPO_ROOT / "src-tauri" / "src" / "commands" / "billing.rs").read_text(encoding="utf-8"),
    )
    for p in problems:
        print(f"  - {p}")
    return 1 if problems else 0


def test_premarked_covers_all_gpt_fallback_keys():
    """三真源对拍：wb2a-types GPT_FALLBACK_MAP/GPT_PREMARKED == billing.rs GPT_PREMARKED。"""
    assert _check_premarked_sync() == 0, (
        "三真源不同步：见上方校验器输出。"
        "新增/删除需授权模型时必须同时更新 crates/wb2a-types/src/models.rs 与 "
        "src-tauri/src/commands/billing.rs。"
    )


def test_models_endpoint_modes_and_bom_tolerance(tmp_path):
    """端到端黑盒校验 /v1/models 的 all / available / 非法模式兜底与 UTF-8 BOM 容错。"""
    with MockUpstream() as mock:
        mock.models = ["gpt-6-astra", "deepseek-v4-pro"]
        app_dir = tmp_path / "workbuddy2api"
        app_dir.mkdir(parents=True, exist_ok=True)
        write_plaintext_accounts(app_dir, active_uid="uid-a", accounts=[("uid-a", "tok-ok")])

        # 带 UTF-8 BOM 的 model_availability.json 与 settings.json
        (app_dir / "settings.json").write_bytes(b"\xef\xbb\xbf" + json.dumps({"model_list_mode": "all"}).encode("utf-8"))
        (app_dir / "model_availability.json").write_bytes(
            b"\xef\xbb\xbf"
            + json.dumps(
                {
                    "accounts": {
                        "uid-a": {
                            "gpt-6-astra": {"source": "runtime-11102", "firstSeenMs": 1, "lastSeenMs": 1},
                        }
                    }
                }
            ).encode("utf-8")
        )

        # 1. mode=all（CLI/settings 均指 all）
        with SidecarProcess(tmp_path, upstream_base=mock.base_url, extra_args=["--model-list-mode", "all"]) as proc:
            with proc.client() as c:
                res = c.get("/v1/models")
                assert res.status_code == 200
                by_id = {m["id"]: m for m in res.json()["data"]}
                assert by_id["gpt-6-astra"]["availability"] == "unavailable"
                assert by_id["deepseek-v4-pro"]["availability"] == "available"

        # 2. mode=available 过滤不可用模型
        (app_dir / "settings.json").write_text(json.dumps({"model_list_mode": "available"}), encoding="utf-8")
        with SidecarProcess(tmp_path, upstream_base=mock.base_url, extra_args=["--model-list-mode", "available"]) as proc:
            with proc.client() as c:
                res = c.get("/v1/models")
                assert res.status_code == 200
                ids = [m["id"] for m in res.json()["data"]]
                assert "gpt-6-astra" not in ids
                assert "deepseek-v4-pro" in ids

        # 3. 非法 CLI 参数被拒绝；配置文件含非法模式则内核退回 all（向后兼容）
        (app_dir / "settings.json").write_text(json.dumps({"model_list_mode": "bogus"}), encoding="utf-8")
        with SidecarProcess(tmp_path, upstream_base=mock.base_url) as proc:
            with proc.client() as c:
                res = c.get("/v1/models")
                assert res.status_code == 200
                by_id = {m["id"]: m for m in res.json()["data"]}
                assert by_id["gpt-6-astra"]["availability"] == "unavailable"
