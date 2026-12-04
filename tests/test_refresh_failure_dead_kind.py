"""
tests/test_refresh_failure_dead_kind.py
refresh token 失败必须带「死法标签」（吸收上游 misakano7545/workbuddy2api-panel `369526f1`）。

上游对两种决策相反的情况共用同一个 12153 信封：真被吊销（`invalid_grant: refresh token revoked`，
平台批量清 session，重登即恢复）与网关层直接回 HTML 页（边缘拦截，RT 可能还活着）。
本仓旧实现更糟：`r.json()` 失败被 `except Exception` 一把抓成「刷新 token 网络失败」——
边缘拦截的 401 HTML 页被报成网络故障，运维会去查网络而不是查账号。

标签只进报错文案与日志，不进状态机、不改惩罚逻辑（与上游同口径）。
"""

import httpx
import pytest

import converter
from converter import (
    CredentialManager,
    _refresh_dead_kind,
    _refresh_failure_detail,
)


class _Resp:
    def __init__(self, status_code=200, text="", json_data=None, json_raises=False):
        self.status_code = status_code
        self.text = text
        self._json = json_data
        self._json_raises = json_raises

    def json(self):
        if self._json_raises:
            raise ValueError("Expecting value: line 1 column 1 (char 0)")
        return self._json


class _Client:
    """httpx.Client 的最小替身：只实现 _refresh / _refresh_session_tokens 用到的上下文管理与 post。"""

    def __init__(self, resp=None, exc=None):
        self._resp = resp
        self._exc = exc

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        return False

    def post(self, url, headers=None, json=None):
        if self._exc is not None:
            raise self._exc
        return self._resp


@pytest.fixture
def cred_with_session(tmp_path, monkeypatch):
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    import json
    import time

    acc = tmp_path / "workbuddy2api" / "accounts.json"
    acc.parent.mkdir(parents=True, exist_ok=True)
    acc.write_text(
        json.dumps(
            {
                "active_uid": "uid-alpha",
                "accounts": {
                    "uid-alpha": {
                        "auth": {
                            "accessToken": "token-alpha",
                            "refreshToken": "rt-alpha",
                            # 已过期：_refresh_session_tokens 会先按 uid 重读 accounts.json，新鲜会话未过期则直接返回
                            "expiresAt": int(time.time() * 1000) - 1000,
                        },
                        "account": {"uid": "uid-alpha", "nickname": "阿尔法号"},
                    }
                },
            }
        ),
        encoding="utf-8",
    )
    monkeypatch.setattr(converter, "_accounts_sig", (0.0, 0))
    monkeypatch.setattr(converter, "_accounts_cache", ("", {}))
    return CredentialManager()


def _patch_client(monkeypatch, client):
    monkeypatch.setattr(converter.httpx, "Client", lambda timeout=None: client)


# ---------------------------------------------------------------------------
# 纯函数：死法标签
# ---------------------------------------------------------------------------


@pytest.mark.parametrize(
    "data, expected",
    [
        ({"code": 12153, "msg": "invalid_grant: refresh token revoked"}, "revoked"),
        ({"code": 12153, "msg": "refresh token expired"}, "expired"),
        ({"code": 12153, "msg": "invalid_grant: something else"}, "invalid_grant"),
        ({"code": 12153, "msg": "opaque"}, "12153"),
        ("<html><body>401 Authorization Required</body></html>", "gateway_html"),
        ({"code": 500, "msg": "boom"}, "unknown"),
        ("plain text gateway page", "non_json"),
        (["not", "a", "dict"], "unknown"),
    ],
)
def test_refresh_dead_kind_classification(data, expected):
    assert _refresh_dead_kind(data) == expected


def test_refresh_failure_detail_includes_status_and_kind():
    assert _refresh_failure_detail(200, {"code": 12153, "msg": "invalid_grant: refresh token revoked"}) == (
        "HTTP 200，code=12153，kind=revoked：invalid_grant: refresh token revoked"
    )
    assert _refresh_failure_detail(403, {"code": 403, "msg": "forbidden"}) == "HTTP 403，code=403，kind=unknown：forbidden"


# ---------------------------------------------------------------------------
# 活跃账号路径：CredentialManager._refresh（抛 RuntimeError）
# ---------------------------------------------------------------------------


def test_refresh_gateway_html_401_is_not_reported_as_network_failure(cred_with_session, monkeypatch):
    _patch_client(monkeypatch, _Client(resp=_Resp(401, text="<html><body>401 Authorization Required</body></html>", json_raises=True)))

    with pytest.raises(RuntimeError) as ei:
        cred_with_session._refresh()
    msg = str(ei.value)
    assert "网络失败" not in msg
    assert "非 JSON" in msg
    assert "HTTP 401" in msg
    assert "kind=gateway_html" in msg


def test_refresh_revoked_token_carries_revoked_kind(cred_with_session, monkeypatch):
    _patch_client(
        monkeypatch,
        _Client(resp=_Resp(200, json_data={"code": 12153, "msg": "invalid_grant: refresh token revoked"})),
    )

    with pytest.raises(RuntimeError) as ei:
        cred_with_session._refresh()
    msg = str(ei.value)
    assert "刷新 token 失败" in msg
    assert "code=12153" in msg
    assert "kind=revoked" in msg
    assert "revoked" in msg.split("kind=revoked", 1)[1]  # 上游原文保留在文案里可追溯


def test_refresh_true_network_failure_keeps_network_wording(cred_with_session, monkeypatch):
    _patch_client(monkeypatch, _Client(exc=httpx.ConnectTimeout("timed out")))

    with pytest.raises(RuntimeError) as ei:
        cred_with_session._refresh()
    assert "刷新 token 网络失败" in str(ei.value)
    assert "timed out" in str(ei.value)


def test_refresh_non_dict_json_does_not_crash_with_attribute_error(cred_with_session, monkeypatch):
    """上游偶发回 JSON 数组/字符串：旧实现 `data.get` 直接 AttributeError，文案里什么都看不出来。"""
    _patch_client(monkeypatch, _Client(resp=_Resp(502, json_data=["bad", "gateway"])))

    with pytest.raises(RuntimeError) as ei:
        cred_with_session._refresh()
    assert "刷新 token 失败" in str(ei.value)
    assert "HTTP 502" in str(ei.value)


# ---------------------------------------------------------------------------
# 指定 uid 路径：_refresh_session_tokens（只记日志、吞异常）—— 日志同样要带死法标签
# ---------------------------------------------------------------------------


def test_refresh_session_tokens_logs_dead_kind(cred_with_session, monkeypatch):
    logged = []
    monkeypatch.setattr(converter, "_log", lambda msg, level="info": logged.append(msg))
    _patch_client(
        monkeypatch,
        _Client(resp=_Resp(200, json_data={"code": 12153, "msg": "invalid_grant: refresh token revoked"})),
    )

    session = {"auth": {"accessToken": "x", "refreshToken": "rt", "expiresAt": 1}, "account": {"uid": "uid-alpha"}}
    cred_with_session._refresh_session_tokens("uid-alpha", session)  # 不抛异常

    assert any("刷新账号" in line and "kind=revoked" in line for line in logged), logged


def test_refresh_session_tokens_gateway_html_is_not_logged_as_exception(cred_with_session, monkeypatch):
    logged = []
    monkeypatch.setattr(converter, "_log", lambda msg, level="info": logged.append(msg))
    _patch_client(
        monkeypatch,
        _Client(resp=_Resp(401, text="<html>blocked</html>", json_raises=True)),
    )

    session = {"auth": {"accessToken": "x", "refreshToken": "rt", "expiresAt": 1}, "account": {"uid": "uid-alpha"}}
    cred_with_session._refresh_session_tokens("uid-alpha", session)

    assert not any("异常" in line and "Expecting value" in line for line in logged), logged
    assert any("响应异常" in line and "kind=gateway_html" in line and "HTTP 401" in line for line in logged), logged


def test_refresh_session_tokens_network_failure_still_logs_as_exception(cred_with_session, monkeypatch):
    logged = []
    monkeypatch.setattr(converter, "_log", lambda msg, level="info": logged.append(msg))
    _patch_client(monkeypatch, _Client(exc=httpx.ConnectError("refused")))

    session = {"auth": {"accessToken": "x", "refreshToken": "rt", "expiresAt": 1}, "account": {"uid": "uid-alpha"}}
    cred_with_session._refresh_session_tokens("uid-alpha", session)

    assert any("异常" in line and "refused" in line for line in logged), logged
