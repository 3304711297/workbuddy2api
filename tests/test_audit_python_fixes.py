"""审计修复回归测试（Python 内核 P1/P2 缺陷）。"""
import asyncio
import json
import threading
import pytest
from fastapi.testclient import TestClient

import converter
from request_pacer import RequestPacer


def test_pacer_context_reuse_does_not_leak_concurrency():
    async def _run():
        pacer = RequestPacer(max_concurrency=2, min_interval_ms=0)
        ctx = pacer.acquire("glm-5.3")
        async with ctx:
            assert pacer._current_concurrency == 1
        assert pacer._current_concurrency == 0
        assert ctx._acquired is False
        # 模拟重试复用同一 ctx 时，在 _enter 阶段（未置 _acquired=True 前）抛 CancelledError
        async def _cancelled_enter(model=None):
            raise asyncio.CancelledError()

        pacer._enter = _cancelled_enter
        with pytest.raises(asyncio.CancelledError):
            async with ctx:
                pass
        assert pacer._current_concurrency == 0
        assert pacer._semaphore._value == 2

    asyncio.run(_run())


def test_check_auth_handles_non_ascii_and_lowercase_bearer(monkeypatch):
    monkeypatch.setitem(converter.CONFIG, "api_key", "secret-key-123")
    # 非 ASCII 头应返回 401 而非 TypeError 500
    with pytest.raises(converter.HTTPException) as exc:
        converter._check_auth("Bearer 密钥\u4e2d\u6587", None)
    assert exc.value.status_code == 401

    # 标准小写 bearer 前缀应正常通过
    converter._check_auth("bearer secret-key-123", None)


def test_messages_auth_requires_bearer_prefix(monkeypatch):
    monkeypatch.setitem(converter.CONFIG, "api_key", "secret-key-123")
    client = TestClient(converter.app, headers={"Host": "127.0.0.1:8787"})
    # 缺少 Bearer 前缀的 Authorization 不应绕过鉴权
    res = client.post(
        "/v1/messages",
        headers={"Authorization": "secret-key-123"},
        json={"model": "glm-5.3", "messages": [{"role": "user", "content": "hi"}]},
    )
    assert res.status_code == 401


def test_non_dict_json_payload_returns_400(monkeypatch):
    monkeypatch.setitem(converter.CONFIG, "api_key", None)
    monkeypatch.setitem(converter.CONFIG, "cred", object())
    client = TestClient(converter.app, headers={"Host": "127.0.0.1:8787"})
    for path in ("/v1/chat/completions", "/v1/messages", "/v1/responses"):
        res = client.post(path, json=[1, 2, 3])
        assert res.status_code == 400, f"{path} 应返回 400 而非 {res.status_code}"


def test_sanitize_log_text_redacts_base64_bearer_and_case():
    raw = "err: bearer abcDEF123+/==XYZ end"
    sanitized = converter._sanitize_log_text(raw)
    assert "abcDEF123+/==XYZ" not in sanitized
    assert "***" in sanitized


def test_non_streaming_probe_released_on_completion(monkeypatch):
    monkeypatch.setitem(converter.CONFIG, "api_key", None)
    monkeypatch.setitem(converter.CONFIG, "cred", object())
    converter._PROBE_INFLIGHT.clear()

    class _DummyRotator:
        mode = "failover"

        def get_retry_budget(self, model):
            return 0

        def resolve_header_overrides(self, *args, **kwargs):
            return None, None

        def select_account(self, model, **kwargs):
            converter._acquire_probe("uid-probe-1", model)
            return "uid-probe-1", {"Authorization": "Bearer x"}

    monkeypatch.setattr(converter, "_get_rotator", lambda: _DummyRotator())

    class _FakeResp:
        status_code = 200

        async def aread(self):
            return b""

        async def aiter_lines(self):
            yield 'data: {"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]}'
            yield "data: [DONE]"

    class _FakeStreamCtx:
        async def __aenter__(self):
            return _FakeResp()

        async def __aexit__(self, *args):
            return False

    class _FakeClient:
        def stream(self, *args, **kwargs):
            return _FakeStreamCtx()

    class _FakeClientCtx:
        async def __aenter__(self):
            return _FakeClient()

        async def __aexit__(self, *args):
            return False

    monkeypatch.setattr(converter, "_shared_client_ctx", lambda **kwargs: _FakeClientCtx())
    monkeypatch.setattr(converter, "_record_usage", lambda *args, **kwargs: None)
    monkeypatch.setattr(converter, "_mark_model_available", lambda *args, **kwargs: None)
    monkeypatch.setattr(converter, "_clear_account_cooldown", lambda *args, **kwargs: None)

    client = TestClient(converter.app, headers={"Host": "127.0.0.1:8787"})
    res = client.post(
        "/v1/chat/completions",
        json={"model": "glm-5.3", "stream": False, "messages": [{"role": "user", "content": "hi"}]},
    )
    assert res.status_code == 200
    assert ("uid-probe-1", "glm-5.3") not in converter._PROBE_INFLIGHT


def test_messages_blank_refusal_on_last_attempt_returns_502_not_500(monkeypatch):
    monkeypatch.setitem(converter.CONFIG, "api_key", None)
    monkeypatch.setitem(converter.CONFIG, "cred", object())

    class _DummyRotator:
        mode = "off"

        def get_retry_budget(self, model):
            return 0

        def resolve_header_overrides(self, *args, **kwargs):
            return None, None

        def select_account(self, model, **kwargs):
            return "uid-1", {"Authorization": "Bearer x"}

    monkeypatch.setattr(converter, "_get_rotator", lambda: _DummyRotator())

    class _FakeResp:
        status_code = 200

        async def aiter_lines(self):
            yield 'data: {"choices":[{"delta":{"content":"Sorry, I cannot help with that."},"finish_reason":"stop"}]}'
            yield "data: [DONE]"

    class _FakeStreamCtx:
        async def __aenter__(self):
            return _FakeResp()

        async def __aexit__(self, *args):
            return False

    class _FakeClient:
        def stream(self, *args, **kwargs):
            return _FakeStreamCtx()

    class _FakeClientCtx:
        async def __aenter__(self):
            return _FakeClient()

        async def __aexit__(self, *args):
            return False

    monkeypatch.setattr(converter, "_shared_client_ctx", lambda **kwargs: _FakeClientCtx())
    monkeypatch.setattr(converter, "_is_blank_refusal", lambda collected: True)
    monkeypatch.setattr(converter, "_record_usage", lambda *args, **kwargs: None)

    client = TestClient(converter.app, headers={"Host": "127.0.0.1:8787"})
    res = client.post(
        "/v1/messages",
        json={"model": "glm-5.3", "stream": False, "messages": [{"role": "user", "content": "hi"}]},
    )
    assert res.status_code != 500
    assert res.status_code in (200, 502)


def test_accounts_file_concurrent_writes_do_not_collide(tmp_path, monkeypatch):
    acc_file = tmp_path / "accounts.json"
    acc_file.write_text(
        json.dumps({"active_uid": "u1", "accounts": {"u1": {"accessToken": "old"}, "u2": {"accessToken": "old2"}}}),
        encoding="utf-8",
    )
    monkeypatch.setattr(converter, "_accounts_file", lambda: acc_file)
    errors = []

    def _worker(i):
        try:
            for j in range(10):
                converter._set_active_account("u1" if (i + j) % 2 == 0 else "u2")
        except Exception as e:
            errors.append(e)

    threads = [threading.Thread(target=_worker, args=(i,)) for i in range(4)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()

    assert not errors, f"并发写 accounts.json 发生异常: {errors}"
    data = json.loads(acc_file.read_text(encoding="utf-8"))
    assert data["active_uid"] in ("u1", "u2")


def test_probe_released_on_early_http_error_and_null_pacer(monkeypatch):
    """非流式早退（400/11140/403）与 _get_pacer()=None 时，三条入口都不得泄漏探针或崩 AttributeError。"""
    monkeypatch.setitem(converter.CONFIG, "api_key", None)
    monkeypatch.setitem(converter.CONFIG, "cred", object())
    monkeypatch.setattr(converter, "_get_pacer", lambda: None)
    monkeypatch.setattr(converter, "_record_usage", lambda *args, **kwargs: None)
    monkeypatch.setattr(converter, "_record_rate_limit", lambda *args, **kwargs: None)

    class _DummyRotator:
        mode = "failover"

        def get_retry_budget(self, model):
            return 0

        def resolve_header_overrides(self, *args, **kwargs):
            return None, None

        def select_account(self, model, **kwargs):
            converter._acquire_probe("uid-probe-early", model)
            return "uid-probe-early", {"Authorization": "Bearer x"}

    monkeypatch.setattr(converter, "_get_rotator", lambda: _DummyRotator())

    class _ErrResp:
        def __init__(self, status_code: int, payload: bytes):
            self.status_code = status_code
            self._payload = payload

        async def aread(self):
            return self._payload

    for idx, (path, body_obj, err_code, err_bytes) in enumerate([
        ("/v1/chat/completions", {"model": "glm-5.3", "stream": False, "messages": [{"role": "user", "content": "hi"}]}, 400, b'{"code":11140,"msg":"content blocked"}'),
        ("/v1/messages", {"model": "glm-5.3", "stream": False, "messages": [{"role": "user", "content": "hi"}]}, 403, b'{"error":{"message":"forbidden"}}'),
        ("/v1/responses", {"model": "glm-5.3", "stream": False, "input": "hi"}, 400, b'{"code":11140,"msg":"content blocked"}'),
    ]):
        converter._PROBE_INFLIGHT.clear()

        class _FakeStreamCtx:
            async def __aenter__(self_ctx):
                return _ErrResp(err_code, err_bytes)

            async def __aexit__(self_ctx, *args):
                return False

        class _FakeClient:
            def stream(self_c, *args, **kwargs):
                return _FakeStreamCtx()

        class _FakeClientCtx:
            async def __aenter__(self_c):
                return _FakeClient()

            async def __aexit__(self_c, *args):
                return False

        monkeypatch.setattr(converter, "_shared_client_ctx", lambda **kwargs: _FakeClientCtx())
        client = TestClient(converter.app, headers={"Host": "127.0.0.1:8787"})
        res = client.post(path, json=body_obj)
        assert res.status_code == err_code, f"case {idx} ({path}) 预期 {err_code}, 实际 {res.status_code}"
        assert ("uid-probe-early", "glm-5.3") not in converter._PROBE_INFLIGHT, f"case {idx} ({path}) 泄漏探针"


def test_stream_probe_released_when_pacer_aenter_fails(monkeypatch):
    """流式入口在进入 _stream_upstream 前（pacer.__aenter__）失败时仍须释放探针。"""
    monkeypatch.setitem(converter.CONFIG, "api_key", None)
    monkeypatch.setitem(converter.CONFIG, "cred", object())
    monkeypatch.setitem(converter.CONFIG, "repair_stream_tools", False)

    class _DummyRotator:
        mode = "failover"

        def get_retry_budget(self, model):
            return 0

        def resolve_header_overrides(self, *args, **kwargs):
            return None, None

        def select_account(self, model, **kwargs):
            converter._acquire_probe("uid-stream-fail", model)
            return "uid-stream-fail", {"Authorization": "Bearer x"}

    class _BrokenPacerCtx:
        async def __aenter__(self):
            raise RuntimeError("pacer boom")

        async def __aexit__(self, *args):
            return False

    class _BrokenPacer:
        def acquire(self, model):
            return _BrokenPacerCtx()

    monkeypatch.setattr(converter, "_get_rotator", lambda: _DummyRotator())
    monkeypatch.setattr(converter, "_get_pacer", lambda: _BrokenPacer())

    client = TestClient(converter.app, headers={"Host": "127.0.0.1:8787"}, raise_server_exceptions=False)
    for path, body_obj in [
        ("/v1/chat/completions", {"model": "glm-5.3", "stream": True, "messages": [{"role": "user", "content": "hi"}]}),
        ("/v1/messages", {"model": "glm-5.3", "stream": True, "messages": [{"role": "user", "content": "hi"}]}),
        ("/v1/responses", {"model": "glm-5.3", "stream": True, "input": "hi"}),
    ]:
        converter._PROBE_INFLIGHT.clear()
        client.post(path, json=body_obj)
        assert ("uid-stream-fail", "glm-5.3") not in converter._PROBE_INFLIGHT, f"{path} pacer.__aenter__ 失败后泄漏探针"
