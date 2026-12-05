"""
tests/test_tool_calls_missing_usage_recording.py
工具调用流在末帧 usage 前结束时，记账必须记为异常而不是成功
（吸收上游 misakano7545/workbuddy2api-panel `b749db66`）。

上游实测：模型把 tool_calls 分片发完就给出 finish_reason=tool_calls / [DONE]，
末帧 usage 始终没到，客户端拿着半截 JSON 参数只能拒跑。此前这种流记成 ok=True，
用量面板成功率里看不见它。

判据（三条件同时满足）：
  1. 见过 tool_calls 分片；
  2. 未收到有效末帧 usage；
  3. 请求未显式关闭 stream_options.include_usage。

边界：
  - 状态码仍是 200、发出去的 SSE 字节一个不动（不补 502 错误帧）；
  - 不惩罚/冷却账号（无法可靠归因到单号故障）；
  - 仅将 usage 记录收敛为 ok=False + error="tool_calls stream interrupted before usage"，并落一条警告日志。
"""

import json
import pytest
from starlette.testclient import TestClient

import converter
from converter import _has_usage_payload, _usage_requested


class _FakeStreamResp:
    def __init__(self, chunks: list[bytes], status_code: int = 200):
        self.status_code = status_code
        self._chunks = chunks

    async def __aenter__(self):
        return self

    async def __aexit__(self, *exc):
        return False

    async def aiter_bytes(self):
        for c in self._chunks:
            yield c

    async def aread(self):
        return b"".join(self._chunks)


class _FakeAsyncClient:
    def __init__(self, chunks: list[bytes]):
        self._chunks = chunks

    def stream(self, method, url, headers=None, json=None, timeout=None):
        return _FakeStreamResp(self._chunks)


def _sse_frame(obj: dict | str) -> bytes:
    if isinstance(obj, str):
        return f"data: {obj}\n\n".encode("utf-8")
    return f"data: {json.dumps(obj, ensure_ascii=False)}\n\n".encode("utf-8")


@pytest.fixture
def stream_sandbox(tmp_path, monkeypatch):
    usage_file = tmp_path / "usage.jsonl"
    monkeypatch.setitem(converter.CONFIG, "usage_log", str(usage_file))
    monkeypatch.setitem(converter.CONFIG, "log_path", str(tmp_path / "proxy.log"))
    monkeypatch.setattr(converter, "_ACCOUNT_COOLDOWNS", {})
    monkeypatch.setattr(converter, "_RATE_LIMIT_STATE", {})

    class _DummyCred:
        def get_active_uid(self):
            return "uid-test"

        def get_headers(self):
            return {"Authorization": "Bearer tok", "X-User-Id": "uid-test"}

    monkeypatch.setitem(converter.CONFIG, "cred", _DummyCred())
    monkeypatch.setattr(converter, "_get_rotator", lambda: None)
    return usage_file, tmp_path / "proxy.log"


# ---------------------------------------------------------------------------
# 1. 纯函数边界
# ---------------------------------------------------------------------------


@pytest.mark.parametrize(
    "body, expected",
    [
        ({}, True),
        ({"stream_options": None}, True),
        ({"stream_options": {}}, True),
        ({"stream_options": {"include_usage": True}}, True),
        ({"stream_options": {"include_usage": False}}, False),
    ],
)
def test_usage_requested_contract(body, expected):
    assert _usage_requested(body) is expected


@pytest.mark.parametrize(
    "usage, expected",
    [
        (None, False),
        ({}, False),
        ({"prompt_tokens": None, "total_tokens": None}, False),
        ({"total_tokens": 0}, True),
        ({"prompt_tokens": 12, "completion_tokens": 5}, True),
    ],
)
def test_has_usage_payload_contract(usage, expected):
    assert _has_usage_payload(usage) is expected


# ---------------------------------------------------------------------------
# 2. 流式端到端：tool_calls 缺末帧 usage
# ---------------------------------------------------------------------------


def test_tool_calls_stream_without_usage_records_failure_keeps_200(stream_sandbox, monkeypatch):
    usage_file, log_file = stream_sandbox
    chunks = [
        _sse_frame({"choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "bash", "arguments": "{\"cmd\":"}}]}}]}),
        _sse_frame({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
        _sse_frame("[DONE]"),
    ]
    monkeypatch.setattr(converter, "_shared_client", lambda timeout=None: _FakeAsyncClient(chunks))

    client = TestClient(converter.app, headers={"Host": "127.0.0.1:8787"})
    res = client.post(
        "/v1/chat/completions",
        json={"model": "deepseek-v4.1-flash", "stream": True, "messages": [{"role": "user", "content": "hi"}]},
    )

    assert res.status_code == 200
    assert "data: [DONE]" in res.text
    assert "upstream_error" not in res.text
    assert converter._ACCOUNT_COOLDOWNS == {}

    lines = [json.loads(l) for l in usage_file.read_text(encoding="utf-8").splitlines() if l.strip()]
    assert len(lines) == 1
    assert lines[0]["ok"] is False
    assert lines[0]["error"] == "tool_calls stream interrupted before usage"
    assert "工具调用流在末帧 usage 前结束" in log_file.read_text(encoding="utf-8")


def test_tool_calls_stream_with_usage_records_success(stream_sandbox, monkeypatch):
    usage_file, _ = stream_sandbox
    chunks = [
        _sse_frame({"choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "bash", "arguments": "{}"}}]}}]}),
        _sse_frame({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
        _sse_frame({"choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}}),
        _sse_frame("[DONE]"),
    ]
    monkeypatch.setattr(converter, "_shared_client", lambda timeout=None: _FakeAsyncClient(chunks))

    client = TestClient(converter.app, headers={"Host": "127.0.0.1:8787"})
    res = client.post(
        "/v1/chat/completions",
        json={"model": "deepseek-v4.1-flash", "stream": True, "messages": [{"role": "user", "content": "hi"}]},
    )
    assert res.status_code == 200
    lines = [json.loads(l) for l in usage_file.read_text(encoding="utf-8").splitlines() if l.strip()]
    assert len(lines) == 1
    assert lines[0]["ok"] is True
    assert lines[0]["error"] is None


def test_plain_text_stream_without_usage_still_records_success(stream_sandbox, monkeypatch):
    """非 tool_calls 流（普通文本）缺 usage 不误判为异常。"""
    usage_file, _ = stream_sandbox
    chunks = [
        _sse_frame({"choices": [{"index": 0, "delta": {"role": "assistant", "content": "hello world, this is a complete reply."}}]}),
        _sse_frame({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
        _sse_frame("[DONE]"),
    ]
    monkeypatch.setattr(converter, "_shared_client", lambda timeout=None: _FakeAsyncClient(chunks))

    client = TestClient(converter.app, headers={"Host": "127.0.0.1:8787"})
    res = client.post(
        "/v1/chat/completions",
        json={"model": "deepseek-v4.1-flash", "stream": True, "messages": [{"role": "user", "content": "hi"}]},
    )
    assert res.status_code == 200
    lines = [json.loads(l) for l in usage_file.read_text(encoding="utf-8").splitlines() if l.strip()]
    assert len(lines) == 1
    assert lines[0]["ok"] is True
    assert lines[0]["error"] is None


def test_tool_calls_stream_with_include_usage_false_records_success(stream_sandbox, monkeypatch):
    """客户端显式关闭 stream_options.include_usage 时，缺 usage 是预期行为，不得误报失败。"""
    usage_file, _ = stream_sandbox
    chunks = [
        _sse_frame({"choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "bash", "arguments": "{}"}}]}}]}),
        _sse_frame({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
        _sse_frame("[DONE]"),
    ]
    monkeypatch.setattr(converter, "_shared_client", lambda timeout=None: _FakeAsyncClient(chunks))

    client = TestClient(converter.app, headers={"Host": "127.0.0.1:8787"})
    res = client.post(
        "/v1/chat/completions",
        json={
            "model": "deepseek-v4.1-flash",
            "stream": True,
            "stream_options": {"include_usage": False},
            "messages": [{"role": "user", "content": "hi"}],
        },
    )
    assert res.status_code == 200
    lines = [json.loads(l) for l in usage_file.read_text(encoding="utf-8").splitlines() if l.strip()]
    assert len(lines) == 1
    assert lines[0]["ok"] is True
    assert lines[0]["error"] is None
