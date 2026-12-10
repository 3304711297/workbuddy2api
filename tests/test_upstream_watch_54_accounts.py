"""Regression tests (TDD RED->GREEN) for Issue #54 account lifecycle & refresh resilience fixes."""

from __future__ import annotations

import asyncio
import json
import sys
import time
from pathlib import Path

import httpx
import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import converter  # noqa: E402
from token_refresher import BackgroundTokenRefresher  # noqa: E402


@pytest.fixture(autouse=True)
def _clean_account_globals(monkeypatch):
    monkeypatch.setattr(converter, "_accounts_sig", (0.0, 0))
    monkeypatch.setattr(converter, "_accounts_cache", ("", {}))
    if hasattr(converter, "_accounts_token_fp"):
        converter._accounts_token_fp.clear()
    converter._ACCOUNT_COOLDOWNS.clear()
    converter._RATE_LIMIT_STATE.clear()
    yield
    if hasattr(converter, "_accounts_token_fp"):
        converter._accounts_token_fp.clear()
    converter._ACCOUNT_COOLDOWNS.clear()
    converter._RATE_LIMIT_STATE.clear()


# ---------------------------------------------------------------------------
# 1. Deleting the last account must NOT silently fall back to residual .info
# ---------------------------------------------------------------------------

def test_empty_managed_accounts_json_does_not_fall_back_to_residual_info(tmp_path, monkeypatch):
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    app_dir = tmp_path / "workbuddy2api"
    app_dir.mkdir(parents=True)
    acc_file = app_dir / "accounts.json"
    info_file = tmp_path / "workbuddy-desktop.info"
    info_file.write_text(
        json.dumps({
            "account": {"uid": "deleted-uid", "nickname": "Ghost"},
            "auth": {"accessToken": "ghost-tok", "expiresAt": int(time.time() * 1000) + 3600_000},
        }),
        encoding="utf-8",
    )

    # 1) accounts.json 不存在时：legacy .info 兼容路径仍正常工作
    cm = converter.CredentialManager(path=info_file)
    assert cm._read_raw()["auth"]["accessToken"] == "ghost-tok"
    assert [u for u, _ in cm.list_all_accounts()] == ["deleted-uid"]

    # 2) accounts.json 已存在并由多账号管理，但用户删光了最后一个账号：严禁偷偷回退读遗留 .info
    acc_file.write_text(json.dumps({"active_uid": "", "accounts": {}}), encoding="utf-8")
    cm2 = converter.CredentialManager(path=info_file)
    assert cm2.list_all_accounts() == []
    with pytest.raises(RuntimeError):
        cm2._read_raw()


# ---------------------------------------------------------------------------
# 2. Relogin / rotated token clears stale 14015 account_fault cooldown & refresher fail_count
# ---------------------------------------------------------------------------

def test_relogin_token_change_clears_14015_account_fault_but_keeps_restriction_and_credit(tmp_path, monkeypatch):
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    app_dir = tmp_path / "workbuddy2api"
    app_dir.mkdir(parents=True)
    acc_file = app_dir / "accounts.json"

    def write_accounts(u1_at: str, u1_rt: str, extra: str = ""):
        acc_file.write_text(
            json.dumps({
                "active_uid": "u1",
                "accounts": {
                    "u1": {
                        "account": {"uid": "u1", "nickname": f"U1{extra}"},
                        "auth": {"accessToken": u1_at, "refreshToken": u1_rt, "expiresAt": 9999999999999},
                    },
                    "u2": {
                        "account": {"uid": "u2", "nickname": "U2"},
                        "auth": {"accessToken": "u2-at", "refreshToken": "u2-rt", "expiresAt": 9999999999999},
                    },
                },
            }),
            encoding="utf-8",
        )

    write_accounts("tok-v1", "rt-v1")
    converter._read_all_accounts(force=True)

    # 记录 u1 的 14015 account_fault 与 14018 credit_exhausted，以及 u2 的 account_fault
    converter._record_rate_limit(
        "glm-5.3",
        json.dumps({"code": 14015, "msg": "token invalid"}),
        uid="u1",
        status_code=401,
    )
    converter._record_rate_limit(
        "glm-5.2",
        json.dumps({"code": 14018, "msg": "credit exhausted"}),
        uid="u1",
        status_code=402,
    )
    converter._record_rate_limit(
        "glm-5.3",
        json.dumps({"code": 14015, "msg": "token invalid"}),
        uid="u2",
        status_code=401,
    )
    assert converter._ACCOUNT_COOLDOWNS[("u1", "glm-5.3")]["kind"] == "account_fault"

    # 仅改昵称（凭证未换）触发重载：不得清除 account_fault
    write_accounts("tok-v1", "rt-v1", extra="-renamed-12345")
    converter._read_all_accounts(force=True)
    assert ("u1", "glm-5.3") in converter._ACCOUNT_COOLDOWNS

    # 重登换了新 token：清除 u1 的 14015 account_fault，保留 credit_exhausted 与 u2 的冷却
    write_accounts("tok-v2-relogin", "rt-v2-relogin")
    converter._read_all_accounts(force=True)
    assert ("u1", "glm-5.3") not in converter._ACCOUNT_COOLDOWNS
    assert ("u1", "glm-5.2") in converter._ACCOUNT_COOLDOWNS
    assert ("u2", "glm-5.3") in converter._ACCOUNT_COOLDOWNS


def test_token_refresher_resets_fail_count_when_session_no_longer_near_expiry():
    near = [True]
    refreshed = {"n": 0}

    class _CredMgr:
        def peek_active_session(self):
            exp = int((time.time() + (60 if near[0] else 7200)) * 1000)
            return {"auth": {"accessToken": "tok", "expiresAt": exp}}

        def _refresh(self):
            refreshed["n"] += 1
            raise RuntimeError("transient refresh boom")

    refresher = BackgroundTokenRefresher(credential_manager=_CredMgr(), threshold_seconds=1800.0)
    assert asyncio.run(refresher.check_and_refresh()) is False
    assert refresher.fail_count == 1

    # 外部重登或手动刷新使凭据不再临期：check_and_refresh 应将 fail_count 复位为 0
    near[0] = False
    assert asyncio.run(refresher.check_and_refresh()) is False
    assert refresher.fail_count == 0


# ---------------------------------------------------------------------------
# 3. Grace fallback on transient refresh failure inside 60s buffer window
# ---------------------------------------------------------------------------

def _write_single_account(tmp_path, monkeypatch, expires_offset_sec: float) -> converter.CredentialManager:
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    app_dir = tmp_path / "workbuddy2api"
    app_dir.mkdir(parents=True, exist_ok=True)
    acc_file = app_dir / "accounts.json"
    acc_file.write_text(
        json.dumps({
            "active_uid": "u1",
            "accounts": {
                "u1": {
                    "account": {"uid": "u1"},
                    "auth": {
                        "accessToken": "still-valid-tok",
                        "refreshToken": "rt-1",
                        "expiresAt": int((time.time() + expires_offset_sec) * 1000),
                    },
                }
            },
        }),
        encoding="utf-8",
    )
    monkeypatch.setattr(converter, "_get_turing_device_token", lambda: None)
    return converter.CredentialManager()


def test_get_headers_falls_back_to_valid_token_on_transient_refresh_failure_only(tmp_path, monkeypatch):
    # Case A: 在 60s 提前窗口内 (+30s) 遇网络故障 -> 告警后放行旧 token
    cm = _write_single_account(tmp_path, monkeypatch, expires_offset_sec=30.0)

    class _TimeoutClient:
        def __init__(self, timeout=None):
            pass

        def __enter__(self):
            return self

        def __exit__(self, *args):
            return False

        def post(self, *args, **kwargs):
            raise httpx.ConnectError("transient timeout")

    monkeypatch.setattr(converter.httpx, "Client", _TimeoutClient)
    hdrs = cm.get_headers()
    assert hdrs["Authorization"] == "Bearer still-valid-tok"

    # Case B: 同样的 +30s 窗口，但遇 HTTP 502 网关故障 -> 也放行旧 token
    class _Http502Client(_TimeoutClient):
        def post(self, *args, **kwargs):
            class _R:
                status_code = 502
                text = "<html>502 Bad Gateway</html>"

                def json(self):
                    raise ValueError("not json")

            return _R()

    monkeypatch.setattr(converter.httpx, "Client", _Http502Client)
    hdrs2 = cm.get_headers()
    assert hdrs2["Authorization"] == "Bearer still-valid-tok"

    # Case C: 遇到明确吊销 (12153 / revoked / HTTP 401) -> 绝不宽限，必须抛 RuntimeError
    class _RevokedClient(_TimeoutClient):
        def post(self, *args, **kwargs):
            class _R:
                status_code = 200
                text = ""

                def json(self):
                    return {"code": 12153, "msg": "invalid_grant: refresh token revoked"}

            return _R()

    monkeypatch.setattr(converter.httpx, "Client", _RevokedClient)
    with pytest.raises(RuntimeError):
        cm.get_headers()

    # Case D: Token 已真过期 (-5s) 遇网络异常 -> 绝不放行过期 token
    cm_expired = _write_single_account(tmp_path, monkeypatch, expires_offset_sec=-5.0)
    monkeypatch.setattr(converter, "_accounts_sig", (0.0, 0))
    monkeypatch.setattr(converter, "_accounts_cache", ("", {}))
    monkeypatch.setattr(converter.httpx, "Client", _TimeoutClient)
    with pytest.raises(RuntimeError):
        cm_expired.get_headers()
