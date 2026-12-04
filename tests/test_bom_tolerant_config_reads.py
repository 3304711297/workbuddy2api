"""
tests/test_bom_tolerant_config_reads.py
配置读取边界必须容忍 UTF-8 BOM（吸收上游 misakano7545/workbuddy2api-panel `ede60451`）。

触发面：Windows 记事本「另存为 → UTF-8 带 BOM」、Windows PowerShell 5.1 的
`Set-Content -Encoding UTF8` / `Out-File`（默认带 BOM）手改过的
settings.json / accounts.json / model_settings.json / model_availability.json / legacy .info
以 `\\ufeff` 开头 —— `json.loads` 直接抛 `Unexpected UTF-8 BOM`，`serde_json::from_str` 同样失败。

本仓的失败形态比上游更隐蔽（上游是 Fatalf 启动即死，本仓全部静默回退默认值）：
  - Rust `load_app_config()` 回退 `AppConfig::default()` → 界面显示默认值 → 用户随手一保存，
    整对象覆盖写盘，port / api_key / rotate 策略全部被抹回默认；
  - Python `load_app_settings()` 回退 `{}` → 调度策略静默退回 `off`；
  - Python `_read_all_accounts()` 回退 `("", {})` → 内核「没有账号」。
"""

import json
import pathlib
import re
import time

import pytest

import converter
from converter import CredentialManager

BOM = "\ufeff"
_ROOT = pathlib.Path(__file__).resolve().parents[1]
_RUST_SRC = _ROOT / "src-tauri" / "src"


def _write_bom(path: pathlib.Path, data: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(BOM + json.dumps(data, ensure_ascii=False, indent=2), encoding="utf-8")


def _bom_accounts(uid: str = "uid-alpha") -> dict:
    return {
        "active_uid": uid,
        "accounts": {
            uid: {
                "auth": {"accessToken": "token-alpha", "expiresAt": int(time.time() * 1000) + 3600000},
                "account": {"uid": uid, "nickname": "阿尔法号"},
            },
            "uid-beta": {
                "auth": {"accessToken": "token-beta", "expiresAt": int(time.time() * 1000) + 3600000},
                "account": {"uid": "uid-beta", "nickname": "贝塔号"},
            },
        },
    }


# ---------------------------------------------------------------------------
# 对照组：证明 BOM 确实会让裸 json.loads 失败，否则下面所有断言都是空过
# ---------------------------------------------------------------------------


def test_control_group_bare_json_loads_rejects_bom(tmp_path):
    p = tmp_path / "x.json"
    _write_bom(p, {"a": 1})
    with pytest.raises(json.JSONDecodeError, match="BOM"):
        json.loads(p.read_text(encoding="utf-8"))


# ---------------------------------------------------------------------------
# Python 内核侧：五类配置读取边界
# ---------------------------------------------------------------------------


def test_settings_json_with_bom_is_hot_loaded(tmp_path, monkeypatch):
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    monkeypatch.setattr(converter, "_settings_sig", (0.0, 0))
    monkeypatch.setattr(converter, "_settings_cache", {})
    _write_bom(tmp_path / "workbuddy2api" / "settings.json", {"rotate_mode": "roundrobin", "port": 9000})

    data = converter.load_app_settings()
    assert data["rotate_mode"] == "roundrobin"
    assert data["port"] == 9000


def test_accounts_json_with_bom_keeps_all_accounts(tmp_path, monkeypatch):
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    monkeypatch.setattr(converter, "_accounts_sig", (0.0, 0))
    monkeypatch.setattr(converter, "_accounts_cache", ("", {}))
    _write_bom(tmp_path / "workbuddy2api" / "accounts.json", _bom_accounts())

    active_uid, accounts = converter._read_all_accounts()
    assert active_uid == "uid-alpha"
    assert set(accounts) == {"uid-alpha", "uid-beta"}


def test_active_uid_helper_reads_bom_accounts(tmp_path, monkeypatch):
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    _write_bom(tmp_path / "workbuddy2api" / "accounts.json", _bom_accounts("uid-beta"))

    assert converter._active_uid() == "uid-beta"


def test_set_active_account_reads_bom_and_rewrites_without_bom(tmp_path, monkeypatch):
    """读 BOM 账号文件切换 active_uid 必须成功，且回写后文件不再带 BOM（与上游「BOM 剥净」同口径）。"""
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    acc_file = tmp_path / "workbuddy2api" / "accounts.json"
    _write_bom(acc_file, _bom_accounts("uid-alpha"))

    assert converter._set_active_account("uid-beta") is True
    raw = acc_file.read_bytes()
    assert not raw.startswith(b"\xef\xbb\xbf")
    assert json.loads(raw.decode("utf-8"))["active_uid"] == "uid-beta"


def test_model_settings_with_bom_is_loaded(tmp_path, monkeypatch):
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    monkeypatch.setattr(converter, "_model_settings_sig", (0.0, 0))
    monkeypatch.setattr(converter, "_model_settings_cache", {})
    _write_bom(tmp_path / "workbuddy2api" / "model_settings.json", {"reasoning_effort": "high"})

    assert converter._load_model_settings()["reasoning_effort"] == "high"


def test_model_availability_with_bom_is_loaded(tmp_path, monkeypatch):
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    monkeypatch.setattr(converter, "_availability_sig", (0.0, 0))
    monkeypatch.setattr(converter, "_availability_cache", {})
    _write_bom(
        tmp_path / "workbuddy2api" / "model_availability.json",
        {"accounts": {"uid-alpha": {"gpt-5.5": {"source": "runtime-11102"}}}},
    )

    assert "gpt-5.5" in converter._load_availability()["accounts"]["uid-alpha"]


def test_legacy_info_with_bom_is_valid_and_readable(tmp_path, monkeypatch):
    """无 accounts.json 时回退 legacy .info：带 BOM 的 .info 既是合法凭据、也能被读出 token。"""
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))  # accounts.json 不存在 → 走 .info 回退
    info = tmp_path / "workbuddy-desktop.info"
    _write_bom(info, {"account": {"uid": "uid-alpha"}, "auth": {"accessToken": "tok-info"}})

    assert converter._is_valid_auth_json(info) is True
    cred = CredentialManager(path=info)
    assert cred._read_raw()["auth"]["accessToken"] == "tok-info"


def test_credential_manager_reads_bom_accounts_json(tmp_path, monkeypatch):
    """CredentialManager._read_raw 经 accounts.json 取活跃会话时，BOM 不得让会话消失。"""
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    _write_bom(tmp_path / "workbuddy2api" / "accounts.json", _bom_accounts())

    session = CredentialManager()._read_raw()
    assert session["account"]["uid"] == "uid-alpha"


def test_refresh_writeback_reads_bom_accounts_and_rewrites_clean(tmp_path, monkeypatch):
    """按 uid 刷新 token 的写回路径同样先读 accounts.json：BOM 不得让「写回刷新 token」静默失败。"""
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    acc_file = tmp_path / "workbuddy2api" / "accounts.json"
    data = _bom_accounts()
    # 目标账号 token 已过期 → 触发刷新；refreshToken 必须存在否则该路径直接 return
    data["accounts"]["uid-beta"]["auth"]["expiresAt"] = int(time.time() * 1000) - 1000
    data["accounts"]["uid-beta"]["auth"]["refreshToken"] = "rt-beta"
    _write_bom(acc_file, data)
    monkeypatch.setattr(converter, "_accounts_sig", (0.0, 0))
    monkeypatch.setattr(converter, "_accounts_cache", ("", {}))

    class _Resp:
        status_code = 200

        def json(self):
            return {
                "code": 0,
                "data": {"accessToken": "tok-new", "expiresIn": 3600, "domain": "copilot.tencent.com"},
            }

    class _Client:
        def __enter__(self):
            return self

        def __exit__(self, *exc):
            return False

        def post(self, url, headers=None, json=None):
            return _Resp()

    monkeypatch.setattr(converter.httpx, "Client", lambda timeout=None: _Client())
    session = converter._read_all_accounts()[1]["uid-beta"]
    CredentialManager()._refresh_session_tokens("uid-beta", session)

    raw = acc_file.read_bytes()
    assert not raw.startswith(b"\xef\xbb\xbf")
    assert json.loads(raw.decode("utf-8"))["accounts"]["uid-beta"]["auth"]["accessToken"] == "tok-new"


# ---------------------------------------------------------------------------
# Rust 桌面端侧：四个用户可手改的 JSON 读取点必须经 BOM 剥除 helper
# （settings.json / accounts.json + desktop .info / model_settings.json / model_availability.json）
# ---------------------------------------------------------------------------


def _rust_fn_body(rel: str, fn_name: str) -> str:
    """取顶层函数体（从签名后的首个 `{` 到首个顶格 `}`）；LF/CRLF 检出下结果一致。"""
    src = (_RUST_SRC / rel).read_text(encoding="utf-8")
    m = re.search(rf"\n(?:pub(?:\([^)]*\))? )?fn {re.escape(fn_name)}\b[^{{;]*?\{{", src)
    assert m, f"{rel}: 找不到 fn {fn_name}"
    end = src.find("\n}", m.end())
    assert end > m.end(), f"{rel}: fn {fn_name} 函数体边界定位失败"
    return src[m.end():end]


def test_rust_user_editable_json_readers_go_through_bom_stripping_helper():
    sites = [
        ("lib.rs", "load_app_config", 1),                 # settings.json
        ("commands/shared.rs", "load_accounts_state", 2),  # accounts.json + desktop .info
        ("commands/billing.rs", "load_model_settings", 1),
        ("commands/billing.rs", "load_unavailable_models", 1),
    ]
    for rel, fn_name, expected in sites:
        body = _rust_fn_body(rel, fn_name)
        assert body.count("read_text_strip_bom(") >= expected, f"{rel}::{fn_name} 未经 BOM 剥除 helper 读取"
        assert "std::fs::read_to_string(" not in body, f"{rel}::{fn_name} 仍绕过 helper 直读"


def test_rust_bom_helper_has_its_own_unit_test():
    """helper 语义由 Rust 单测锁定（剥且只剥一个前导 BOM、无 BOM 时原样返回）；这里防止它被顺手删掉。"""
    src = (_RUST_SRC / "commands" / "shared.rs").read_text(encoding="utf-8")
    assert "fn read_text_strip_bom" in src
    assert "fn strips_leading_bom_and_leaves_bomless_text_untouched" in src
