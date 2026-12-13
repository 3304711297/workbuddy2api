"""Regression tests (TDD RED->GREEN) for Upstream Watch Issue #55 adopted improvements.

Covers:
1. HTTP 200 SSE in-band error frame detection, pre-output zero-byte failover & cooldown,
   late/post-output error frame cooldown without replay (misakano7545 301d30af / PR #366).
2. Anthropic `models.list` response shape on `GET /v1/models` with CORS security intact
   (misakano7545 c02ffb33 / PR #363).
3. CN checkin early stop when `active=False` and CST `end_time` has expired, fail-open otherwise
   (misakano7545 4ba936cb / PR #373).
4. `_build_responses_usage` defensive handling for null/non-int tokens, non-dict details,
   and `completion_thinking_tokens` fallback (misakano7545 888f24c7 / PR #355).
"""

from __future__ import annotations

import asyncio
import datetime
import json
import sys
import time
from pathlib import Path
from typing import AsyncGenerator

import httpx
import pytest
from starlette.testclient import TestClient

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import converter  # noqa: E402
from responses_compat import chat_response_to_responses, _build_responses_usage  # noqa: E402


@pytest.fixture(autouse=True)
def _reset_watch_55_state(monkeypatch, tmp_path):
    converter._ACCOUNT_COOLDOWNS.clear()
    converter._RATE_LIMIT_STATE.clear()
    converter._reset_restriction_state()
    converter._PROBE_INFLIGHT.clear()
    converter._MODELS_CACHE.clear()
    monkeypatch.setitem(converter.CONFIG, "failover_jitter", False)
    monkeypatch.setitem(converter.CONFIG, "api_key", "")
    monkeypatch.setitem(converter.CONFIG, "usage_log", str(tmp_path / "usage.jsonl"))
    monkeypatch.setattr(converter, "_USAGE_RING_SOURCE", None)
    converter._USAGE_RING.clear()
    monkeypatch.setattr(converter, "_USAGE_RING_POS", 0)
    monkeypatch.setattr(converter, "_MODELS_TRANSPORT_OVERRIDE", None)
    yield
    converter._ACCOUNT_COOLDOWNS.clear()
    converter._RATE_LIMIT_STATE.clear()
    converter._reset_restriction_state()
    converter._PROBE_INFLIGHT.clear()
    converter._MODELS_CACHE.clear()


class _FakeCredMgr:
    def __init__(self, accounts=None, active="u1"):
        self._accounts = accounts or {
            "u1": {
                "account": {"uid": "u1", "nickname": "Acc1"},
                "auth": {"accessToken": "tok-1", "expiresAt": 9999999999999},
            },
            "u2": {
                "account": {"uid": "u2", "nickname": "Acc2"},
                "auth": {"accessToken": "tok-2", "expiresAt": 9999999999999},
            },
        }
        self._active = active

    def get_active_uid(self) -> str:
        return self._active

    def list_all_accounts(self):
        return list(self._accounts.items())

    def switch_active_account(self, uid: str) -> None:
        self._active = uid

    def get_headers_for_uid(self, uid: str) -> dict:
        tok = self._accounts[uid]["auth"]["accessToken"]
        return {"Authorization": f"Bearer {tok}", "X-User-Id": uid, "X-Domain": "www.codebuddy.cn"}

    def get_headers(self) -> dict:
        return self.get_headers_for_uid(self._active)

    def get_active_session(self) -> dict:
        return self._accounts[self._active]


def _install_fake_streams(monkeypatch, responses: list[tuple[int, list[bytes]]]):
    queue = list(responses)
    sent_auths: list[str] = []

    class _Resp:
        def __init__(self, status_code: int, chunks: list[bytes]):
            self.status_code = status_code
            self._chunks = chunks
            self.headers = {}

        async def aiter_bytes(self) -> AsyncGenerator[bytes, None]:
            for ch in self._chunks:
                yield ch

        async def aiter_lines(self) -> AsyncGenerator[str, None]:
            text = b"".join(self._chunks).decode("utf-8", "replace")
            for ln in text.splitlines():
                yield ln

        async def aread(self) -> bytes:
            return b"".join(self._chunks)

        async def __aenter__(self):
            return self

        async def __aexit__(self, *args):
            return False

    class _Client:
        def stream(self, method, url, headers=None, **kwargs):
            sent_auths.append((headers or {}).get("Authorization", ""))
            status_code, chunks = queue.pop(0)
            return _Resp(status_code, chunks)

    class _Ctx:
        async def __aenter__(self):
            return _Client()

        async def __aexit__(self, *args):
            return False

    monkeypatch.setattr(converter, "_shared_client_ctx", lambda timeout=None: _Ctx())
    monkeypatch.setattr(httpx, "AsyncClient", lambda **kwargs: _Ctx())
    return sent_auths


# ---------------------------------------------------------------------------
# 1. HTTP 200 SSE in-band error frames (misakano7545 301d30af / PR #366)
# ---------------------------------------------------------------------------

def test_extract_sse_error_frame_classifies_error_envelopes_only():
    assert converter._extract_sse_error_frame({"error": {"message": "rate limit", "code": 6004}}) is not None
    assert converter._extract_sse_error_frame({"code": 6004, "msg": "rate limit"}) is not None
    assert converter._extract_sse_error_frame({"code": "14018", "displayMsg": {"zh": "额度已用尽"}}) is not None
    # Normal chunks with choices or pure usage or code=0 must NOT match
    assert converter._extract_sse_error_frame({"choices": [{"delta": {"content": "hi"}}], "error": {"x": 1}}) is None
    assert converter._extract_sse_error_frame({"choices": [], "usage": {"prompt_tokens": 10}}) is None
    assert converter._extract_sse_error_frame({"code": 0, "data": {"ok": True}}) is None


def test_collect_stream_raises_inband_error_for_200_sse_error_frame():
    class _FakeResp:
        status_code = 200

        def __init__(self, lines):
            self._lines = lines

        async def aiter_lines(self):
            for ln in self._lines:
                yield ln

    with pytest.raises(converter.UpstreamInBandError) as ei:
        asyncio.run(converter._collect_stream(_FakeResp([  # type: ignore[arg-type]
            'data: {"code": 6004, "msg": "rate limit exceeded"}',
            "data: [DONE]",
        ])))
    assert "6004" in ei.value.raw
    assert ei.value.status_code == 200

    with pytest.raises(converter.UpstreamInBandError) as ei2:
        asyncio.run(converter._collect_stream(_FakeResp([  # type: ignore[arg-type]
            'data: {"error": {"message": "quota exhausted", "code": 14018}}',
            'data: {"choices": [{"delta": {}, "finish_reason": "stop"}]}',
            "data: [DONE]",
        ])))
    assert "14018" in ei2.value.raw


def test_collect_stream_preserves_delivered_content_when_late_error_frame_arrives():
    class _FakeResp:
        status_code = 200

        async def aiter_lines(self):
            for ln in (
                'data: {"model":"m","choices":[{"delta":{"content":"real answer"}}]}',
                'data: {"code": 6004, "msg": "late error"}',
                "data: [DONE]",
            ):
                yield ln

    collected, _ = asyncio.run(converter._collect_stream(_FakeResp()))  # type: ignore[arg-type]
    assert collected["choices"][0]["message"]["content"] == "real answer"


@pytest.mark.parametrize(
    ("endpoint", "payload"),
    [
        ("/v1/chat/completions", {"model": "glm-5.3", "stream": False, "messages": [{"role": "user", "content": "hi"}]}),
        ("/v1/messages", {"model": "glm-5.3", "stream": False, "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}]}),
        ("/v1/responses", {"model": "glm-5.3", "stream": False, "input": "hi"}),
    ],
)
def test_nonstream_200_sse_inband_error_triggers_failover_and_cooldown(monkeypatch, endpoint, payload):
    cred = _FakeCredMgr()
    rotator = converter.AccountRotator(cred_mgr=cred, mode="failover")
    monkeypatch.setattr(converter, "_cred", lambda: cred)
    monkeypatch.setattr(converter, "_get_rotator", lambda: rotator)

    err_sse = b'data: {"code": 6004, "msg": "quota limit reached"}\n\ndata: [DONE]\n\n'
    ok_sse = (
        b'data: {"id":"c2","model":"glm-5.3","choices":[{"index":0,"delta":{"role":"assistant","content":"ok from u2"}}]}\n\n'
        b'data: {"id":"c2","model":"glm-5.3","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}\n\n'
        b'data: [DONE]\n\n'
    )
    sent_auths = _install_fake_streams(monkeypatch, [(200, [err_sse]), (200, [ok_sse])])

    client = TestClient(converter.app, headers={"Host": "127.0.0.1:8787"})
    res = client.post(endpoint, json=payload)
    assert res.status_code == 200
    assert res.headers.get("X-WorkBuddy-Active-Account") == "u2"
    assert sent_auths == ["Bearer tok-1", "Bearer tok-2"]
    assert ("u1", "glm-5.3") in converter._ACCOUNT_COOLDOWNS


def test_nonstream_200_sse_inband_error_mode_off_still_records_cooldown(monkeypatch):
    cred = _FakeCredMgr(accounts={
        "u1": {
            "account": {"uid": "u1", "nickname": "Acc1"},
            "auth": {"accessToken": "tok-1", "expiresAt": 9999999999999},
        }
    })
    rotator = converter.AccountRotator(cred_mgr=cred, mode="off")
    monkeypatch.setattr(converter, "_cred", lambda: cred)
    monkeypatch.setattr(converter, "_get_rotator", lambda: rotator)

    err_sse = b'data: {"code": 6004, "msg": "daily limit"}\n\ndata: [DONE]\n\n'
    _install_fake_streams(monkeypatch, [(200, [err_sse])])

    client = TestClient(converter.app, headers={"Host": "127.0.0.1:8787"})
    res = client.post("/v1/chat/completions", json={
        "model": "glm-5.3", "stream": False, "messages": [{"role": "user", "content": "hi"}],
    })
    assert res.status_code != 200
    assert ("u1", "glm-5.3") in converter._ACCOUNT_COOLDOWNS


def test_nonstream_200_sse_11140_content_policy_does_not_failover_or_cooldown(monkeypatch):
    cred = _FakeCredMgr()
    rotator = converter.AccountRotator(cred_mgr=cred, mode="failover")
    monkeypatch.setattr(converter, "_cred", lambda: cred)
    monkeypatch.setattr(converter, "_get_rotator", lambda: rotator)

    err_sse = b'data: {"code": 11140, "msg": "\xe5\x86\x85\xe5\xae\xb9\xe6\x9c\xaa\xe9\x80\x9a\xe8\xbf\x87\xe5\xae\x89\xe5\x85\xa8\xe5\xae\xa1\xe6\xa0\xb8"}\n\ndata: [DONE]\n\n'
    sent_auths = _install_fake_streams(monkeypatch, [(200, [err_sse])])

    client = TestClient(converter.app, headers={"Host": "127.0.0.1:8787"})
    res = client.post("/v1/chat/completions", json={
        "model": "glm-5.3", "stream": False, "messages": [{"role": "user", "content": "hi"}],
    })
    assert res.status_code == 400
    assert sent_auths == ["Bearer tok-1"]
    assert ("u1", "glm-5.3") not in converter._ACCOUNT_COOLDOWNS


def test_stream_200_sse_inband_error_in_window_discards_role_frame_and_failovers(monkeypatch):
    cred = _FakeCredMgr()
    rotator = converter.AccountRotator(cred_mgr=cred, mode="failover")
    monkeypatch.setattr(converter, "_cred", lambda: cred)
    monkeypatch.setattr(converter, "_get_rotator", lambda: rotator)

    # First attempt emits role-only chunk (buffered in observation window) followed by 6004 error frame
    bad_stream = (
        b'data: {"id":"c1","model":"glm-5.3","choices":[{"index":0,"delta":{"role":"assistant","content":""}}]}\n\n'
        b'data: {"code": 6004, "msg": "quota limit reached"}\n\n'
        b'data: [DONE]\n\n'
    )
    good_stream = (
        b'data: {"id":"c2","model":"glm-5.3","choices":[{"index":0,"delta":{"role":"assistant","content":"recovered answer from u2"}}]}\n\n'
        b'data: {"id":"c2","model":"glm-5.3","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":4,"completion_tokens":5,"total_tokens":9}}\n\n'
        b'data: [DONE]\n\n'
    )
    sent_auths = _install_fake_streams(monkeypatch, [(200, [bad_stream]), (200, [good_stream])])

    client = TestClient(converter.app, headers={"Host": "127.0.0.1:8787"})
    res = client.post("/v1/chat/completions", json={
        "model": "glm-5.3", "stream": True, "messages": [{"role": "user", "content": "hi"}],
    })
    assert res.status_code == 200
    assert res.headers.get("X-WorkBuddy-Active-Account") == "u2"
    assert sent_auths == ["Bearer tok-1", "Bearer tok-2"]
    assert ("u1", "glm-5.3") in converter._ACCOUNT_COOLDOWNS
    # role-only chunk from attempt 1 ("id":"c1") must be discarded before failover
    assert '"id":"c1"' not in res.text
    assert '"id": "c1"' not in res.text
    assert "recovered answer from u2" in res.text


def test_stream_200_sse_inband_error_after_output_does_not_replay_but_records_cooldown(monkeypatch, tmp_path):
    cred = _FakeCredMgr()
    rotator = converter.AccountRotator(cred_mgr=cred, mode="failover")
    monkeypatch.setattr(converter, "_cred", lambda: cred)
    monkeypatch.setattr(converter, "_get_rotator", lambda: rotator)

    # Emit reasoning first so attempt_saw_progress becomes True, then an in-band 6004 error frame
    mid_err_stream = (
        b'data: {"id":"c1","model":"glm-5.3","choices":[{"index":0,"delta":{"reasoning_content":"thinking..."}}]}\n\n'
        b'data: {"code": 6004, "msg": "mid-stream rate limit"}\n\n'
        b'data: [DONE]\n\n'
    )
    sent_auths = _install_fake_streams(monkeypatch, [(200, [mid_err_stream])])

    client = TestClient(converter.app, headers={"Host": "127.0.0.1:8787"})
    res = client.post("/v1/chat/completions", json={
        "model": "glm-5.3", "stream": True, "messages": [{"role": "user", "content": "hi"}],
    })
    assert res.status_code == 200
    assert sent_auths == ["Bearer tok-1"]  # replay-safety: never switch account after bytes delivered
    assert "thinking..." in res.text
    assert '"error"' in res.text
    assert "mid-stream rate limit" in res.text
    assert ("u1", "glm-5.3") in converter._ACCOUNT_COOLDOWNS
    rec = json.loads((tmp_path / "usage.jsonl").read_text(encoding="utf-8").strip().splitlines()[-1])
    assert rec["ok"] is False


@pytest.mark.parametrize(
    ("endpoint", "payload"),
    [
        ("/v1/messages", {"model": "glm-5.3", "stream": True, "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}]}),
        ("/v1/responses", {"model": "glm-5.3", "stream": True, "input": "hi"}),
    ],
)
def test_stream_200_sse_inband_error_preserves_message_for_anthropic_and_responses(monkeypatch, endpoint, payload):
    cred = _FakeCredMgr()
    rotator = converter.AccountRotator(cred_mgr=cred, mode="off")
    monkeypatch.setattr(converter, "_cred", lambda: cred)
    monkeypatch.setattr(converter, "_get_rotator", lambda: rotator)

    mid_err_stream = (
        b'data: {"id":"c1","model":"glm-5.3","choices":[{"index":0,"delta":{"reasoning_content":"step 1"}}]}\n\n'
        b'data: {"code": 6004, "msg": "mid-stream quota reached"}\n\n'
        b'data: [DONE]\n\n'
    )
    _install_fake_streams(monkeypatch, [(200, [mid_err_stream])])

    client = TestClient(converter.app, headers={"Host": "127.0.0.1:8787"})
    res = client.post(endpoint, json=payload)
    assert res.status_code == 200
    assert "mid-stream quota reached" in res.text
    assert "message_stop" not in res.text
    assert "response.completed" not in res.text


# ---------------------------------------------------------------------------
# 2. Anthropic models.list shape on GET /v1/models (misakano7545 c02ffb33)
# ---------------------------------------------------------------------------

def test_list_models_anthropic_shape_by_header_and_beta_param(tmp_path, monkeypatch):
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    monkeypatch.setattr(converter, "_MODELS_TRANSPORT_OVERRIDE", httpx.MockTransport(
        lambda req: httpx.Response(200, json={"code": 0, "data": {"models": [{"id": "glm-5.3"}, {"id": "deepseek-v4-pro"}]}})
    ))

    client = TestClient(converter.app, headers={"Host": "127.0.0.1:8787"})

    # 1. With anthropic-version header -> Anthropic ListModelsResponse
    res_hdr = client.get("/v1/models", headers={"anthropic-version": "2023-06-01"})
    assert res_hdr.status_code == 200
    body = res_hdr.json()
    assert "object" not in body
    assert body["has_more"] is False
    assert isinstance(body["data"], list) and len(body["data"]) > 0
    assert body["first_id"] == body["data"][0]["id"]
    assert body["last_id"] == body["data"][-1]["id"]
    first = body["data"][0]
    assert first["type"] == "model"
    assert first["display_name"] == first["id"]
    assert first["created_at"] == "2025-01-01T00:00:00Z"

    # 2. With ?beta query param -> Anthropic ListModelsResponse
    res_beta = client.get("/v1/models?beta=true")
    assert res_beta.status_code == 200
    assert res_beta.json()["has_more"] is False
    assert res_beta.json()["data"][0]["type"] == "model"

    # 3. With x-api-key only (no anthropic-version, no ?beta) -> stays OpenAI list
    res_oai = client.get("/v1/models", headers={"x-api-key": "ignored-when-unconfigured"})
    assert res_oai.status_code == 200
    assert res_oai.json()["object"] == "list"

    # 4. Direct Python 0-arg call stays backwards-compatible
    direct = asyncio.run(converter.list_models())
    assert direct["object"] == "list"

    # 5. OriginGuard security boundary remains enforced (no null Origin, no CORS header)
    res_null = client.get("/v1/models", headers={"Origin": "null", "anthropic-version": "2023-06-01"})
    assert res_null.status_code == 403
    res_local = client.get("/v1/models", headers={"Origin": "http://127.0.0.1:3000", "anthropic-version": "2023-06-01"})
    assert res_local.status_code == 200
    assert "access-control-allow-origin" not in {k.lower() for k in res_local.headers}


def test_list_models_anthropic_empty_returns_null_cursor_ids(tmp_path, monkeypatch):
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    monkeypatch.setattr(converter, "_MODELS_TRANSPORT_OVERRIDE", httpx.MockTransport(
        lambda req: httpx.Response(200, json={"code": 0, "data": {"models": []}})
    ))
    monkeypatch.setattr(converter, "DEFAULT_MODELS", [])
    client = TestClient(converter.app, headers={"Host": "127.0.0.1:8787"})
    res = client.get("/v1/models", headers={"anthropic-version": "2023-06-01"})
    assert res.status_code == 200
    assert res.json() == {"data": [], "has_more": False, "first_id": None, "last_id": None}


# ---------------------------------------------------------------------------
# 3. CN checkin early stop when active=False and end_time expired (4ba936cb)
# ---------------------------------------------------------------------------

def _mock_checkin_client(monkeypatch, status_payload, claim_payload=None):
    calls = {"status": 0, "claim": 0}

    class _SyncResp:
        def __init__(self, status_code, payload):
            self.status_code = status_code
            self._payload = payload

        def json(self):
            return self._payload

    class _SyncClient:
        def __init__(self, **kw):
            pass

        def post(self, url, **kw):
            if "checkin-activity-status" in url:
                calls["status"] += 1
                return _SyncResp(200, status_payload)
            calls["claim"] += 1
            return _SyncResp(200, claim_payload or {"code": 0, "data": {"credit": 100, "streak_days": 1}})

        def __enter__(self):
            return self

        def __exit__(self, *a):
            return False

    monkeypatch.setattr(httpx, "Client", _SyncClient)
    return calls


def test_checkin_claim_skips_write_when_activity_proven_closed(monkeypatch):
    cred = _FakeCredMgr()
    monkeypatch.setitem(converter.CONFIG, "cred", cred)
    calls = _mock_checkin_client(monkeypatch, {
        "code": 0,
        "data": {"active": False, "today_checked_in": False, "end_time": "2026-12-01 23:59:59"},
    })
    monkeypatch.setattr(
        converter,
        "_now_cst",
        lambda: datetime.datetime(2026, 12, 13, 12, 0, 0, tzinfo=datetime.timezone(datetime.timedelta(hours=8))),
    )

    client = TestClient(converter.app, headers={"Host": "127.0.0.1:8787"})
    res = client.post("/api/checkin/claim")
    assert res.status_code == 200
    d = res.json()
    assert d["ok"] is False
    assert d["status"] == "event_ended"
    assert calls["status"] == 1
    assert calls["claim"] == 0  # must NOT issue write request


@pytest.mark.parametrize(
    ("now_dt", "status_data", "expect_claim_calls"),
    [
        # Date-only end_time is valid through 23:59:59 of that CST day -> fail-open & claim
        (
            datetime.datetime(2026, 12, 13, 23, 59, 0, tzinfo=datetime.timezone(datetime.timedelta(hours=8))),
            {"active": False, "today_checked_in": False, "end_time": "2026-12-13"},
            1,
        ),
        # Past date-only end_time -> closed -> skip claim
        (
            datetime.datetime(2026, 12, 14, 0, 0, 1, tzinfo=datetime.timezone(datetime.timedelta(hours=8))),
            {"active": False, "today_checked_in": False, "end_time": "2026-12-13"},
            0,
        ),
        # active=False with missing or unparseable end_time -> fail-open & claim
        (
            datetime.datetime(2026, 12, 13, 12, 0, 0, tzinfo=datetime.timezone(datetime.timedelta(hours=8))),
            {"active": False, "today_checked_in": False, "end_time": ""},
            1,
        ),
        (
            datetime.datetime(2026, 12, 13, 12, 0, 0, tzinfo=datetime.timezone(datetime.timedelta(hours=8))),
            {"active": False, "today_checked_in": False, "end_time": "not-a-date"},
            1,
        ),
        # active=True even with past end_time -> fail-open & claim
        (
            datetime.datetime(2026, 12, 13, 12, 0, 0, tzinfo=datetime.timezone(datetime.timedelta(hours=8))),
            {"active": True, "today_checked_in": False, "end_time": "2026-12-01 00:00:00"},
            1,
        ),
    ],
)
def test_checkin_claim_date_boundary_and_fail_open(monkeypatch, now_dt, status_data, expect_claim_calls):
    cred = _FakeCredMgr()
    monkeypatch.setitem(converter.CONFIG, "cred", cred)
    calls = _mock_checkin_client(monkeypatch, {"code": 0, "data": status_data})
    monkeypatch.setattr(converter, "_now_cst", lambda: now_dt)

    client = TestClient(converter.app, headers={"Host": "127.0.0.1:8787"})
    res = client.post("/api/checkin/claim")
    assert res.status_code == 200
    assert calls["claim"] == expect_claim_calls


# ---------------------------------------------------------------------------
# 4. _build_responses_usage defensive hardening (misakano7545 888f24c7)
# ---------------------------------------------------------------------------

def test_build_responses_usage_handles_null_tokens_nondict_details_and_thinking_alias():
    # Null top-level tokens must become clean non-negative ints (never None),
    # null cached_tokens must NOT fabricate 0 or emit null,
    # non-dict details must not raise AttributeError.
    u1 = _build_responses_usage({
        "prompt_tokens": None,
        "completion_tokens": None,
        "total_tokens": None,
        "prompt_tokens_details": {"cached_tokens": None},
        "completion_tokens_details": ["unexpected-list"],
        "output_tokens_details": "unexpected-str",
        "completion_thinking_tokens": 37,
    })
    assert u1 is not None
    assert u1["input_tokens"] == 0
    assert u1["output_tokens"] == 0
    assert u1["total_tokens"] == 0
    assert "input_tokens_details" not in u1
    assert u1["output_tokens_details"] == {"reasoning_tokens": 37}

    # Explicit 0 cached_tokens is preserved, while completion_thinking_tokens overrides 0 reasoning_tokens
    u2 = _build_responses_usage({
        "prompt_tokens": 100,
        "completion_tokens": 20,
        "total_tokens": 120,
        "prompt_tokens_details": {"cached_tokens": 0},
        "completion_tokens_details": {"reasoning_tokens": 0},
        "completion_thinking_tokens": 14,
    })
    assert u2 is not None
    assert u2["input_tokens_details"] == {"cached_tokens": 0}
    assert u2["output_tokens_details"] == {"reasoning_tokens": 14}

    # Boolean / negative values must be rejected
    u3 = _build_responses_usage({
        "prompt_tokens": True,
        "completion_tokens": -5,
        "total_tokens": "bad",
        "completion_thinking_tokens": True,
    })
    assert u3 is not None
    assert u3["input_tokens"] == 0
    assert u3["output_tokens"] == 0
    assert u3["total_tokens"] == 0
    assert "output_tokens_details" not in u3
