"""TDD 回归测试：服务端提前吊销 Token（HTTP 401 / 12153 kind=revoked）与签到 503 黑盒修复。

覆盖场景：
1. 上游签到返回 HTML/JSON 401 且本地 expiresAt 尚未到期（refreshToken 仍有效）→
   自动强制刷新一次凭据并重试签到成功；
2. 上游签到返回 401 且刷新返回 12153 kind=revoked →
   向 accounts[uid].auth 持久化写入 invalidReason，日志落盘，并返回清晰可行动报错
   （而非裸 "HTTP 401"），且保留 HTTP 503 防止 Rust 误判为客户端密钥错误；
3. 上游刷新返回 gateway_html（401 HTML 边缘拦截）→
   绝不标记 invalidReason（RT 可能仍有效），成功刷新/重登后清除 invalidReason；
4. 多账号池就绪度评估：已标 invalidReason 的账号 _get_credential_readiness 降为 2 (UNREADY)，
   优先调度健康账号，且 chat 401 时可按需自动刷新或切号；
5. 账号无 _refresh 方法（极简测试桩）遇到 401 签到失败 → 返回清晰可行动报错而非裸 "HTTP 401"。
"""

from __future__ import annotations

import asyncio
import json
import sys
import time
from pathlib import Path

import httpx
import pytest
from starlette.testclient import TestClient

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import converter  # noqa: E402


@pytest.fixture(autouse=True)
def _clean_state(monkeypatch, tmp_path):
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    monkeypatch.setattr(converter, "_accounts_sig", (0.0, 0))
    monkeypatch.setattr(converter, "_accounts_cache", ("", {}))
    if hasattr(converter, "_accounts_token_fp"):
        converter._accounts_token_fp.clear()
    converter._ACCOUNT_COOLDOWNS.clear()
    converter._RATE_LIMIT_STATE.clear()
    monkeypatch.setattr(converter, "_get_turing_device_token", lambda: None)
    old_cred = converter.CONFIG.get("cred")
    old_rotator = converter._ACCOUNT_ROTATOR
    old_log_path = converter.CONFIG.get("log_path")
    yield tmp_path
    converter.CONFIG["cred"] = old_cred
    converter._ACCOUNT_ROTATOR = old_rotator
    converter.CONFIG["log_path"] = old_log_path
    converter._ACCOUNT_COOLDOWNS.clear()
    converter._RATE_LIMIT_STATE.clear()


def _write_accounts_file(tmp_path: Path, accounts: dict, active_uid: str = "u1") -> Path:
    app_dir = tmp_path / "workbuddy2api"
    app_dir.mkdir(parents=True, exist_ok=True)
    p = app_dir / "accounts.json"
    p.write_text(
        json.dumps({"active_uid": active_uid, "accounts": accounts}, ensure_ascii=False, indent=2),
        encoding="utf-8",
    )
    return p


def test_checkin_claim_401_auto_refreshes_and_succeeds(tmp_path, monkeypatch):
    """AT 虽本地未过期但已在服务端失效（401），若 RT 仍有效，签到应自动刷新并成功。"""
    future_ms = int((time.time() + 3600 * 24 * 20) * 1000)
    acc_file = _write_accounts_file(
        tmp_path,
        {
            "u1": {
                "account": {"uid": "u1", "nickname": "晚街"},
                "auth": {
                    "accessToken": "revoked-at",
                    "refreshToken": "alive-rt",
                    "expiresAt": future_ms,
                    "domain": "www.codebuddy.cn",
                },
            }
        },
    )
    converter.CONFIG["cred"] = converter.CredentialManager()

    class _Resp:
        def __init__(self, status_code: int, json_data=None, text: str = ""):
            self.status_code = status_code
            self._json = json_data
            self.text = text

        def json(self):
            if self._json is None:
                raise ValueError("not json")
            return self._json

    calls = []

    class _Client:
        def __init__(self, **kw):
            pass

        def __enter__(self):
            return self

        def __exit__(self, *a):
            return False

        def post(self, url, headers=None, json=None, **kw):
            auth_hdr = (headers or {}).get("Authorization", "")
            calls.append((url, auth_hdr))
            if "/v2/plugin/auth/token/refresh" in url:
                return _Resp(
                    200,
                    json_data={
                        "code": 0,
                        "data": {
                            "accessToken": "fresh-at",
                            "refreshToken": "fresh-rt",
                            "expiresIn": 3600,
                        },
                    },
                )
            if "/v2/billing/meter/checkin-activity-status" in url:
                if auth_hdr == "Bearer revoked-at":
                    return _Resp(401, text="<html><head><title>401 Authorization Required</title></head></html>")
                return _Resp(200, json_data={"code": 0, "data": {"active": True, "today_checked_in": False}})
            if "/v2/billing/meter/daily-checkin" in url:
                assert auth_hdr == "Bearer fresh-at"
                return _Resp(200, json_data={"code": 0, "data": {"credit": 100, "streak_days": 5}})
            raise AssertionError(f"unexpected url: {url}")

    monkeypatch.setattr(httpx, "Client", _Client)
    client = TestClient(converter.app, headers={"Host": "127.0.0.1:8787"})
    res = client.post("/api/checkin/claim")
    assert res.status_code == 200
    body = res.json()
    assert body["ok"] is True
    assert body["credit"] == 100
    assert body["streak_days"] == 5
    saved = json.loads(acc_file.read_text(encoding="utf-8-sig"))
    assert saved["accounts"]["u1"]["auth"]["accessToken"] == "fresh-at"
    assert "invalidReason" not in saved["accounts"]["u1"]["auth"]


def test_checkin_claim_401_with_revoked_rt_persists_invalid_reason_logs_and_gives_actionable_error(tmp_path, monkeypatch):
    """AT 401 且 RT 已 12153/revoked 时：写 invalidReason、记日志、返 503 带清晰中文原因。"""
    future_ms = int((time.time() + 3600 * 24 * 20) * 1000)
    acc_file = _write_accounts_file(
        tmp_path,
        {
            "u1": {
                "account": {"uid": "u1", "nickname": "晚街"},
                "auth": {
                    "accessToken": "dead-at",
                    "refreshToken": "dead-rt",
                    "expiresAt": future_ms,
                    "domain": "www.codebuddy.cn",
                },
            }
        },
    )
    converter.CONFIG["cred"] = converter.CredentialManager()
    logged: list[str] = []
    monkeypatch.setattr(converter, "_log", lambda msg, level="info": logged.append(msg))

    class _Resp:
        def __init__(self, status_code: int, json_data=None, text: str = ""):
            self.status_code = status_code
            self._json = json_data
            self.text = text

        def json(self):
            if self._json is None:
                raise ValueError("not json")
            return self._json

    class _Client:
        def __init__(self, **kw):
            pass

        def __enter__(self):
            return self

        def __exit__(self, *a):
            return False

        def post(self, url, **kw):
            if "/v2/plugin/auth/token/refresh" in url:
                return _Resp(
                    401,
                    json_data={
                        "code": 12153,
                        "msg": "12153:refresh token failed:idsvc token: invalid_grant: refresh token revoked (http 401)",
                    },
                )
            return _Resp(401, text="<html><head><title>401 Authorization Required</title></head></html>")

    monkeypatch.setattr(httpx, "Client", _Client)
    client = TestClient(converter.app, headers={"Host": "127.0.0.1:8787"})
    res = client.post("/api/checkin/claim")
    assert res.status_code == 503
    data = res.json()
    assert data["ok"] is False
    assert "重新" in data["error"] and "登录" in data["error"]
    assert "kind=revoked" in data["error"]
    assert any("签到" in line and "kind=revoked" in line for line in logged), logged

    saved = json.loads(acc_file.read_text(encoding="utf-8-sig"))
    invalid_reason = saved["accounts"]["u1"]["auth"].get("invalidReason") or ""
    assert "12153" in invalid_reason and "revoked" in invalid_reason


def test_refresh_gateway_html_does_not_mark_invalid_reason(tmp_path, monkeypatch):
    """边缘 HTML 401 拦截（kind=gateway_html）不得把账号误标为 invalidReason。"""
    acc_file = _write_accounts_file(
        tmp_path,
        {
            "u1": {
                "account": {"uid": "u1", "nickname": "晚街"},
                "auth": {
                    "accessToken": "at-1",
                    "refreshToken": "rt-1",
                    "expiresAt": 1000,
                    "domain": "www.codebuddy.cn",
                },
            }
        },
    )
    cm = converter.CredentialManager()

    class _Resp:
        status_code = 401
        text = "<html><body>401 Authorization Required</body></html>"

        def json(self):
            raise ValueError("not json")

    class _Client:
        def __init__(self, **kw):
            pass

        def __enter__(self):
            return self

        def __exit__(self, *a):
            return False

        def post(self, *a, **kw):
            return _Resp()

    monkeypatch.setattr(httpx, "Client", _Client)
    with pytest.raises(RuntimeError):
        cm._refresh()
    saved = json.loads(acc_file.read_text(encoding="utf-8-sig"))
    assert "invalidReason" not in saved["accounts"]["u1"]["auth"]


def test_readiness_demotes_revoked_account_and_successful_refresh_clears_invalid_reason(tmp_path, monkeypatch):
    """标了 invalidReason 的账号在选号池降级为 UNREADY(2)，刷新成功后自动清除。"""
    future_ms = int((time.time() + 3600 * 24) * 1000)
    acc_file = _write_accounts_file(
        tmp_path,
        {
            "u1": {
                "account": {"uid": "u1", "nickname": "Dead"},
                "auth": {
                    "accessToken": "at-1",
                    "refreshToken": "rt-1",
                    "expiresAt": future_ms,
                    "invalidReason": "HTTP 401，code=12153，kind=revoked：revoked",
                },
            },
            "u2": {
                "account": {"uid": "u2", "nickname": "Alive"},
                "auth": {
                    "accessToken": "at-2",
                    "refreshToken": "rt-2",
                    "expiresAt": future_ms,
                },
            },
        },
    )
    cm = converter.CredentialManager()
    rotator = converter.AccountRotator(cred_mgr=cm, mode="failover")
    cands = rotator.get_candidate_uids_tiered("glm-5.3-flash")
    assert cands == ["u2", "u1"]

    class _Resp:
        status_code = 200

        def json(self):
            return {
                "code": 0,
                "data": {"accessToken": "at-new", "refreshToken": "rt-new", "expiresIn": 3600},
            }

    class _Client:
        def __init__(self, **kw):
            pass

        def __enter__(self):
            return self

        def __exit__(self, *a):
            return False

        def post(self, *a, **kw):
            return _Resp()

    monkeypatch.setattr(httpx, "Client", _Client)
    cm._refresh()
    saved = json.loads(acc_file.read_text(encoding="utf-8-sig"))
    assert "invalidReason" not in saved["accounts"]["u1"]["auth"]


def test_checkin_fake_cred_401_gives_actionable_error(monkeypatch):
    """无 _refresh 的轻量测试桩遇 401 签到失败也必须输出清晰授权提示而非裸 'HTTP 401'。"""

    class _MinimalCred:
        def get_headers(self):
            return {"Authorization": "Bearer dead", "X-User-Id": "u1"}

    converter.CONFIG["cred"] = _MinimalCred()

    class _Resp:
        status_code = 401
        text = "<html>401</html>"

        def json(self):
            raise ValueError("not json")

    class _Client:
        def __init__(self, **kw):
            pass

        def __enter__(self):
            return self

        def __exit__(self, *a):
            return False

        def post(self, *a, **kw):
            return _Resp()

    monkeypatch.setattr(httpx, "Client", _Client)
    client = TestClient(converter.app, headers={"Host": "127.0.0.1:8787"})
    res = client.post("/api/checkin/claim")
    assert res.status_code == 503
    err = res.json()["error"]
    assert "401" in err
    assert "授权" in err or "登录" in err


@pytest.mark.anyio
async def test_chat_upstream_401_auto_refreshes_once_and_recovers(tmp_path, monkeypatch):
    """对话请求遇上游 401（本地 expiresAt 未过期但服务端提前轮换），自动刷新一次并重试成功。"""
    future_ms = int((time.time() + 3600 * 24) * 1000)
    _write_accounts_file(
        tmp_path,
        {
            "u1": {
                "account": {"uid": "u1", "nickname": "晚街"},
                "auth": {
                    "accessToken": "stale-at",
                    "refreshToken": "alive-rt",
                    "expiresAt": future_ms,
                    "domain": "www.codebuddy.cn",
                },
            }
        },
    )
    converter.CONFIG["cred"] = converter.CredentialManager()
    monkeypatch.setattr(converter, "CONFIG", {**converter.CONFIG, "rotate_mode": "off"})

    class _SyncResp:
        status_code = 200

        def json(self):
            return {
                "code": 0,
                "data": {"accessToken": "fresh-at", "refreshToken": "fresh-rt", "expiresIn": 3600},
            }

    class _SyncClient:
        def __init__(self, **kw):
            pass

        def __enter__(self):
            return self

        def __exit__(self, *a):
            return False

        def post(self, *a, **kw):
            return _SyncResp()

    monkeypatch.setattr(httpx, "Client", _SyncClient)

    seen_auths = []

    def handler(request: httpx.Request) -> httpx.Response:
        auth = request.headers.get("Authorization", "")
        seen_auths.append(auth)
        if auth == "Bearer stale-at":
            return httpx.Response(401, text="<html>401 Authorization Required</html>")
        sse = (
            'data: {"id":"c1","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"role":"assistant","content":"PONG"},"finish_reason":"stop"}]}\n\n'
            'data: [DONE]\n\n'
        )
        return httpx.Response(200, content=sse.encode("utf-8"), headers={"Content-Type": "text/event-stream"})

    transport = httpx.MockTransport(handler)
    async_client = httpx.AsyncClient(transport=transport)
    monkeypatch.setattr(converter, "_shared_client_ctx", lambda timeout=None: _NoCloseAsyncCtx(async_client))

    client = TestClient(converter.app, headers={"Host": "127.0.0.1:8787"})
    res = client.post(
        "/v1/chat/completions",
        json={"model": "glm-5.3-flash", "messages": [{"role": "user", "content": "ping"}], "stream": False},
    )
    await async_client.aclose()
    assert res.status_code == 200
    assert res.json()["choices"][0]["message"]["content"] == "PONG"
    assert seen_auths == ["Bearer stale-at", "Bearer fresh-at"]


class _NoCloseAsyncCtx:
    def __init__(self, client):
        self._client = client

    async def __aenter__(self):
        return self._client

    async def __aexit__(self, *a):
        return False


def test_checkin_status_401_auto_refreshes_and_succeeds(tmp_path, monkeypatch):
    """GET /api/checkin/status 遇到上游 401 且 RT 仍有效时，同样自动刷新并成功返回状态。"""
    future_ms = int((time.time() + 3600 * 24 * 20) * 1000)
    _write_accounts_file(
        tmp_path,
        {
            "u1": {
                "account": {"uid": "u1", "nickname": "晚街"},
                "auth": {
                    "accessToken": "revoked-at",
                    "refreshToken": "alive-rt",
                    "expiresAt": future_ms,
                    "domain": "www.codebuddy.cn",
                },
            }
        },
    )
    converter.CONFIG["cred"] = converter.CredentialManager()

    class _Resp:
        def __init__(self, status_code: int, json_data=None, text: str = ""):
            self.status_code = status_code
            self._json = json_data
            self.text = text

        def json(self):
            if self._json is None:
                raise ValueError("not json")
            return self._json

    class _Client:
        def __init__(self, **kw):
            pass

        def __enter__(self):
            return self

        def __exit__(self, *a):
            return False

        def post(self, url, headers=None, **kw):
            if "/v2/plugin/auth/token/refresh" in url:
                return _Resp(
                    200,
                    json_data={"code": 0, "data": {"accessToken": "fresh-at", "refreshToken": "fresh-rt", "expiresIn": 3600}},
                )
            if (headers or {}).get("Authorization") == "Bearer revoked-at":
                return _Resp(401, text="<html>401</html>")
            return _Resp(200, json_data={"code": 0, "data": {"active": True, "today_checked_in": True}})

    monkeypatch.setattr(httpx, "Client", _Client)
    client = TestClient(converter.app, headers={"Host": "127.0.0.1:8787"})
    res = client.get("/api/checkin/status")
    assert res.status_code == 200
    assert res.json()["ok"] is True
    assert res.json()["data"]["today_checked_in"] is True


def test_rotator_401_fails_over_to_healthy_account_without_rate_limit_pollution(tmp_path):
    """failover 模式下 u1 报 401（并跳过被标 invalidReason 的账号），切到健康账号 u2 且不污染 6004 台账。"""
    future_ms = int((time.time() + 3600 * 24) * 1000)
    _write_accounts_file(
        tmp_path,
        {
            "u1": {
                "account": {"uid": "u1", "nickname": "Dead"},
                "auth": {
                    "accessToken": "at-1",
                    "refreshToken": "rt-1",
                    "expiresAt": future_ms,
                    "invalidReason": "HTTP 401，code=12153，kind=revoked：revoked",
                },
            },
            "u2": {
                "account": {"uid": "u2", "nickname": "Alive"},
                "auth": {"accessToken": "at-2", "refreshToken": "rt-2", "expiresAt": future_ms},
            },
        },
        active_uid="u1",
    )
    cm = converter.CredentialManager()
    rotator = converter.AccountRotator(cred_mgr=cm, mode="failover")

    uid, _ = rotator.select_account("glm-5.3-flash")
    assert uid == "u2"

    # 若单次调用路径直接持 u1 遇到 401，record_failure_and_failover 也应切去健康的 u2
    res = rotator.record_failure_and_failover("u1", "glm-5.3-flash", 401, "<html>401</html>", attempt=0)
    assert res is not None
    assert res[0] == "u2"
    assert "glm-5.3-flash" not in converter._RATE_LIMIT_STATE


def test_background_token_refresher_stops_looping_when_invalid_reason_set():
    """已被标 invalidReason 的过期账号不再触发后台循环刷接口。"""
    from token_refresher import BackgroundTokenRefresher

    refreshed = {"n": 0}

    class _Cred:
        def peek_active_session(self):
            return {
                "auth": {
                    "accessToken": "dead-at",
                    "refreshToken": "dead-rt",
                    "expiresAt": 1000,
                    "invalidReason": "HTTP 401，code=12153，kind=revoked：revoked",
                }
            }

        def _refresh(self):
            refreshed["n"] += 1

    refresher = BackgroundTokenRefresher(credential_manager=_Cred(), threshold_seconds=1800.0)
    assert refresher.is_near_expiry() is False
    assert asyncio.run(refresher.check_and_refresh()) is False
    assert refreshed["n"] == 0
