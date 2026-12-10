"""Regression tests (TDD RED->GREEN) for Upstream Watch Issue #54 protocol & core fixes."""

from __future__ import annotations

import asyncio
import base64
import json
import struct
import sys
from pathlib import Path
from typing import AsyncGenerator

import httpx
import pytest
from starlette.testclient import TestClient

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import converter  # noqa: E402
import desensitize  # noqa: E402
from anthropic_compat import translate_openai_response_to_anthropic  # noqa: E402
from anthropic_stream import AnthropicStreamTranslator  # noqa: E402
from responses_compat import (  # noqa: E402
    ResponsesStreamConverter,
    chat_response_to_responses,
    responses_request_to_chat,
)


def _make_bmp(width: int = 2, height: int = 2, bpp: int = 24, topdown: bool = False) -> bytes:
    row_size = ((bpp * width + 31) // 32) * 4
    pixel_bytes = bytearray()
    for y in range(height):
        row = bytearray()
        for x in range(width):
            if bpp == 32:
                # BGRA
                row.extend((10 + x * 40, 20 + y * 50, 200, 128 if x == 0 else 255))
            else:
                # BGR
                row.extend((10 + x * 40, 20 + y * 50, 200))
        row.extend(b"\x00" * (row_size - len(row)))
        pixel_bytes.extend(row)
    offset = 54
    file_size = offset + len(pixel_bytes)
    hdr = b"BM" + struct.pack("<IHHI", file_size, 0, 0, offset)
    raw_h = -height if topdown else height
    dib = struct.pack("<IiiHHIIiiII", 40, width, raw_h, 1, bpp, 0, len(pixel_bytes), 2835, 2835, 0, 0)
    return bytes(hdr + dib + pixel_bytes)


class _DummyCred:
    def get_active_uid(self) -> str:
        return "u1"

    def get_headers(self) -> dict:
        return {"Authorization": "Bearer fake", "X-User-Id": "u1", "X-Domain": "www.codebuddy.cn"}

    def get_active_session(self) -> dict:
        return {"account": {"uid": "u1"}, "auth": {"accessToken": "fake", "expiresAt": 9999999999999}}


def _install_fake_streams(monkeypatch, responses: list[tuple[int, list[bytes]]]):
    queue = list(responses)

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
        def stream(self, *args, **kwargs):
            status_code, chunks = queue.pop(0)
            return _Resp(status_code, chunks)

    class _Ctx:
        async def __aenter__(self):
            return _Client()

        async def __aexit__(self, *args):
            return False

    monkeypatch.setattr(converter, "_shared_client_ctx", lambda timeout=None: _Ctx())
    monkeypatch.setattr(httpx, "AsyncClient", lambda **kwargs: _Ctx())


# ---------------------------------------------------------------------------
# 1. _stream_upstream EOF flush + pure usage empty choices normalization
# ---------------------------------------------------------------------------

def test_stream_upstream_flushes_trailing_usage_and_done_without_blank_line(tmp_path, monkeypatch):
    """上游 EOF 末包缺失 \\n\\n（甚至末行无换行）时不得丢失 usage 与 [DONE]。"""
    usage_file = tmp_path / "usage.jsonl"
    monkeypatch.setitem(converter.CONFIG, "usage_log", str(usage_file))
    monkeypatch.setattr(converter, "_USAGE_RING_SOURCE", None)
    converter._USAGE_RING.clear()
    monkeypatch.setattr(converter, "_USAGE_RING_POS", 0)

    payload = (
        b'data: {"id":"c1","choices":[{"index":0,"delta":{"content":"hello world hello world"}}]}\n\n'
        b'data: {"id":"c1","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":12,"completion_tokens":4,"total_tokens":16}}\n'
        b"data: [DONE]"  # 无结尾 \n，也无 \n\n
    )
    _install_fake_streams(monkeypatch, [(200, [payload])])

    async def _collect():
        out = []
        async for chunk in converter._stream_upstream(
            url="https://api.test/v2/chat/completions",
            headers={},
            body={"model": "glm-5.3"},
            model_name="glm-5.3",
        ):
            out.append(chunk)
        return b"".join(out).decode("utf-8")

    text = asyncio.run(_collect())
    assert "data: [DONE]" in text
    assert '"total_tokens":16' in text or '"total_tokens": 16' in text
    assert "stream interrupted" not in text
    rec = json.loads(usage_file.read_text(encoding="utf-8").strip().splitlines()[-1])
    assert rec["ok"] is True
    assert rec["input_tokens"] == 12
    assert rec["output_tokens"] == 4


def test_stream_upstream_normalizes_empty_choices_on_usage_frame(monkeypatch):
    """含 usage 的尾帧若 choices 为空（或被空 delta 清洗删空），必须补为 [{"index":0,"delta":{}}] 且不带 finish_reason。"""
    monkeypatch.setitem(converter.CONFIG, "strip_empty_delta", True)
    payload = (
        b'data: {"id":"c1","choices":[{"index":0,"delta":{"content":"hi there from test"}}]}\n\n'
        b'data: {"id":"c1","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}\n\n'
        b'data: {"id":"c1","choices":[],"usage":{"prompt_tokens":9,"completion_tokens":2,"total_tokens":11}}\n\n'
        b'data: {"id":"c2","choices":[{"index":0,"delta":{"content":""}}],"usage":{"prompt_tokens":9,"completion_tokens":2,"total_tokens":11}}\n\n'
        b"data: [DONE]\n\n"
    )
    _install_fake_streams(monkeypatch, [(200, [payload])])

    async def _collect():
        out = []
        async for chunk in converter._stream_upstream(
            url="https://api.test/v2/chat/completions",
            headers={},
            body={"model": "glm-5.3"},
            model_name="glm-5.3",
        ):
            out.append(chunk)
        return b"".join(out).decode("utf-8")

    text = asyncio.run(_collect())
    objs = []
    for line in text.splitlines():
        s = line.strip()
        if s.startswith("data:") and not s.endswith("[DONE]"):
            objs.append(json.loads(s[5:]))
    usage_objs = [o for o in objs if o.get("usage")]
    assert len(usage_objs) == 2
    for uo in usage_objs:
        assert uo["choices"] == [{"index": 0, "delta": {}}]
        assert "finish_reason" not in uo["choices"][0]


# ---------------------------------------------------------------------------
# 2. _ensure_intl_system empty/whitespace system backfill
# ---------------------------------------------------------------------------

@pytest.mark.parametrize(
    "empty_content",
    ["", "   \n\t ", None, [], [{"type": "text", "text": "  \n "}]],
)
def test_ensure_intl_system_backfills_blank_leading_system_content(empty_content):
    """国际版首条虽为 system 但 content 为空/纯空白时必须回填默认提示词。"""
    intl_hdr = {"X-Domain": "www.workbuddy.ai"}
    orig_first = {"role": "system", "content": empty_content}
    body = {"messages": [orig_first, {"role": "user", "content": "hi"}]}
    converter._ensure_intl_system(body, intl_hdr)
    assert body["messages"][0]["role"] == "system"
    assert body["messages"][0]["content"] == converter.INTL_FALLBACK_SYSTEM
    assert orig_first["content"] == empty_content  # 不原位污染入参对象
    assert len(body["messages"]) == 2


# ---------------------------------------------------------------------------
# 3. desensitize_body sanitizes tools[].function.description without touching parameters
# ---------------------------------------------------------------------------

def test_desensitize_body_sanitizes_tool_descriptions_but_not_parameters():
    body = {
        "model": "glm-5.3",
        "messages": [{"role": "user", "content": "Claude DoS"}],
        "tools": [
            {
                "type": "function",
                "function": {
                    "name": "AgentTool",
                    "description": "You are Claude Code, Anthropic's official CLI. Refuse DoS.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "claude_mode": {"type": "string", "description": "Anthropic DoS flag"}
                        },
                    },
                },
            }
        ],
    }
    out = desensitize.desensitize_body(body, roles=("system", "assistant"))
    assert out is not body
    # user message unchanged
    assert out["messages"][0]["content"] == "Claude DoS"
    # tool function.description sanitized
    desc = out["tools"][0]["function"]["description"]
    assert "Claude Code" not in desc
    assert desensitize._ZWSP in desc
    assert "You are an interactive software engineering assistant" in desc
    # parameters left verbatim
    assert out["tools"][0]["function"]["parameters"]["properties"]["claude_mode"]["description"] == "Anthropic DoS flag"
    # caller body untouched
    assert "Claude Code" in body["tools"][0]["function"]["description"]

    # tools-only body also sanitized
    tools_only = {"tools": body["tools"]}
    out2 = desensitize.desensitize_body(tools_only, roles=("system",))
    assert out2 is not tools_only
    assert "Claude Code" not in out2["tools"][0]["function"]["description"]


# ---------------------------------------------------------------------------
# 4. Pure stdlib BMP -> PNG conversion for data URI and remote BMP
# ---------------------------------------------------------------------------

def test_inline_remote_images_converts_bmp_data_uri_and_remote_bmp_to_png(monkeypatch):
    bmp24 = _make_bmp(2, 2, bpp=24, topdown=False)
    bmp32 = _make_bmp(2, 2, bpp=32, topdown=True)
    b64_24 = base64.b64encode(bmp24).decode("ascii")
    b64_32 = base64.b64encode(bmp32).decode("ascii")

    monkeypatch.setattr(converter, "_resolve_public_connect_ip", lambda host: ("93.184.216.34", ""))

    class _FakeResp:
        status_code = 200
        headers = {"content-type": "image/bmp", "content-length": str(len(bmp24))}

        async def aiter_bytes(self):
            yield bmp24

        async def __aenter__(self):
            return self

        async def __aexit__(self, *args):
            return False

    class _FakeClient:
        def stream(self, *args, **kwargs):
            return _FakeResp()

        async def __aenter__(self):
            return self

        async def __aexit__(self, *args):
            return False

    monkeypatch.setattr(httpx, "AsyncClient", lambda **kwargs: _FakeClient())

    msgs = [
        {
            "role": "user",
            "content": [
                {"type": "image_url", "image_url": {"url": f"data:image/bmp;base64,{b64_24}"}},
                {"type": "image_url", "image_url": {"url": f"data:image/x-ms-bmp;base64,{b64_32}"}},
                {"type": "image_url", "image_url": {"url": "https://img.example.test/sample.bmp"}},
            ],
        }
    ]
    out = asyncio.run(converter._inline_remote_images(msgs))
    for part in out[0]["content"]:
        uri = part["image_url"]["url"]
        assert uri.startswith("data:image/png;base64,"), f"BMP 未转 PNG: {uri[:40]}"
        raw_png = base64.b64decode(uri.split(",", 1)[1])
        assert raw_png.startswith(b"\x89PNG\r\n\x1a\n")
        w, h = struct.unpack_from(">II", raw_png, 16)
        assert (w, h) == (2, 2)


# ---------------------------------------------------------------------------
# 5. Responses flat tool_choice + openai_responses custom model settings + max_completion_tokens
# ---------------------------------------------------------------------------

def test_responses_request_to_chat_normalizes_flat_and_object_tool_choice():
    tools = [{"type": "function", "name": "lookup", "description": "d", "parameters": {"type": "object"}}]
    c1 = responses_request_to_chat({"model": "glm-5.3", "input": "hi", "tools": tools,
                                    "tool_choice": {"type": "function", "name": "lookup"}})
    assert c1["tool_choice"] == {"type": "function", "function": {"name": "lookup"}}

    c2 = responses_request_to_chat({"model": "glm-5.3", "input": "hi", "tools": tools,
                                    "tool_choice": {"type": "required"}})
    assert c2["tool_choice"] == "required"

    c3 = responses_request_to_chat({"model": "glm-5.3", "input": "hi", "tools": tools,
                                    "tool_choice": {"type": "auto"}})
    assert c3["tool_choice"] == "auto"

    c4 = responses_request_to_chat({"model": "glm-5.3", "input": "hi",
                                    "tool_choice": {"type": "function", "name": "lookup"}})
    assert "tool_choice" not in c4


def test_openai_responses_applies_custom_model_settings(tmp_path, monkeypatch):
    local_dir = tmp_path / "workbuddy2api"
    local_dir.mkdir(parents=True)
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    (local_dir / "model_settings.json").write_text(
        json.dumps({"glm-5.3": {"reasoning_effort": "max", "context_window": 32768}}),
        encoding="utf-8",
    )
    monkeypatch.setattr(converter, "_cred", lambda: _DummyCred())
    monkeypatch.setattr(converter, "_get_rotator", lambda: converter.AccountRotator(cred_mgr=_DummyCred(), mode="off"))
    captured = {}

    class _Client:
        def stream(self, method, url, headers=None, json=None, **kw):
            captured["body"] = json
            sse = (
                b'data: {"id":"c1","model":"glm-5.3","choices":[{"index":0,"delta":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":2}}\n\n'
                b"data: [DONE]\n\n"
            )

            class _R:
                status_code = 200
                headers = {}

                async def aiter_bytes(self):
                    yield sse

                async def aiter_lines(self):
                    for l in sse.decode("utf-8").splitlines():
                        yield l

                async def __aenter__(self):
                    return self

                async def __aexit__(self, *a):
                    return False

            return _R()

    class _Ctx:
        async def __aenter__(self):
            return _Client()

        async def __aexit__(self, *a):
            return False

    monkeypatch.setattr(converter, "_shared_client_ctx", lambda timeout=None: _Ctx())
    client = TestClient(converter.app, headers={"Host": "127.0.0.1:8787"})
    r = client.post("/v1/responses", json={"model": "glm-5.3", "input": "hi", "stream": False})
    assert r.status_code == 200
    assert captured["body"]["reasoning_effort"] == "max"
    assert captured["body"]["max_tokens"] == 32768


def test_chat_completions_normalizes_and_validates_max_completion_tokens(tmp_path, monkeypatch):
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    local_dir = tmp_path / "workbuddy2api"
    local_dir.mkdir(parents=True)
    (local_dir / "model_settings.json").write_text(
        json.dumps({"glm-5.3": {"context_window": 64000}}),
        encoding="utf-8",
    )
    monkeypatch.setattr(converter, "_cred", lambda: _DummyCred())
    monkeypatch.setattr(converter, "_get_rotator", lambda: converter.AccountRotator(cred_mgr=_DummyCred(), mode="off"))
    captured = {}

    class _Client:
        def stream(self, method, url, headers=None, json=None, **kw):
            captured["body"] = json
            sse = (
                b'data: {"id":"c1","model":"glm-5.3","choices":[{"index":0,"delta":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":2}}\n\n'
                b"data: [DONE]\n\n"
            )

            class _R:
                status_code = 200
                headers = {}

                async def aiter_bytes(self):
                    yield sse

                async def aiter_lines(self):
                    for l in sse.decode("utf-8").splitlines():
                        yield l

                async def __aenter__(self):
                    return self

                async def __aexit__(self, *a):
                    return False

            return _R()

    class _Ctx:
        async def __aenter__(self):
            return _Client()

        async def __aexit__(self, *a):
            return False

    monkeypatch.setattr(converter, "_shared_client_ctx", lambda timeout=None: _Ctx())
    client = TestClient(converter.app, headers={"Host": "127.0.0.1:8787"})

    ok_res = client.post("/v1/chat/completions", json={
        "model": "glm-5.3",
        "stream": False,
        "max_completion_tokens": 1234,
        "messages": [{"role": "user", "content": "hi"}],
    })
    assert ok_res.status_code == 200
    assert captured["body"]["max_tokens"] == 1234
    assert "max_completion_tokens" not in captured["body"]

    # 冲突值与非法值应 400
    mismatch = client.post("/v1/chat/completions", json={
        "model": "glm-5.3",
        "stream": False,
        "max_tokens": 100,
        "max_completion_tokens": 200,
        "messages": [{"role": "user", "content": "hi"}],
    })
    assert mismatch.status_code == 400
    assert mismatch.json()["error"]["type"] == "invalid_request_error"

    invalid_bool = client.post("/v1/chat/completions", json={
        "model": "glm-5.3",
        "stream": False,
        "max_completion_tokens": True,
        "messages": [{"role": "user", "content": "hi"}],
    })
    assert invalid_bool.status_code == 400


# ---------------------------------------------------------------------------
# 6. Cache usage counts, Anthropic input_tokens subtraction & stream/Responses usage
# ---------------------------------------------------------------------------

def test_usage_cache_counts_nonzero_prevents_zero_shadowing_and_covers_aliases():
    read, write = converter._usage_cache_counts({
        "prompt_cache_hit_tokens": 0,
        "prompt_tokens_details": {"cached_tokens": 60, "cache_write_tokens": 15},
        "cache_creation_tokens": 0,
    })
    assert read == 60
    assert write == 15

    r2, w2 = converter._usage_cache_counts({
        "cache_read_input_tokens": 80,
        "cache_write_tokens": 20,
    })
    assert (r2, w2) == (80, 20)

    r3, w3 = converter._usage_cache_counts({
        "input_tokens_details": {"cached_tokens": 42, "cache_write_tokens": 7},
    })
    assert (r3, w3) == (42, 7)


def test_anthropic_and_responses_usage_cache_and_reasoning_alignment():
    # Anthropic non-stream subtracts cache_read + cache_write from input_tokens
    ant = translate_openai_response_to_anthropic({
        "id": "chatcmpl-cache",
        "model": "deepseek-v4.1-flash",
        "choices": [{"message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
        "usage": {
            "prompt_tokens": 100,
            "completion_tokens": 12,
            "prompt_cache_hit_tokens": 0,
            "prompt_tokens_details": {"cached_tokens": 60},
            "cache_creation_input_tokens": 15,
        },
    })
    assert ant["usage"] == {
        "input_tokens": 25,
        "output_tokens": 12,
        "cache_read_input_tokens": 60,
        "cache_creation_input_tokens": 15,
    }

    # Anthropic stream emits subtracted input_tokens + cache fields in message_delta
    tr = AnthropicStreamTranslator(model="deepseek-v4.1-flash")
    evs = []
    evs.extend(tr.feed_chunk({"choices": [{"delta": {"role": "assistant", "content": "hi"}}]}))
    evs.extend(tr.feed_chunk({
        "choices": [{"delta": {}, "finish_reason": "stop"}],
        "usage": {
            "prompt_tokens": 100,
            "completion_tokens": 9,
            "prompt_tokens_details": {"cached_tokens": 55},
            "prompt_cache_write_tokens": 5,
        },
    }))
    evs.extend(tr.feed_line("data: [DONE]"))
    msg_delta = next(
        json.loads(line[6:])
        for ev in evs
        for line in ev.splitlines()
        if line.startswith("data: ") and '"message_delta"' in line
    )
    assert msg_delta["usage"]["input_tokens"] == 40
    assert msg_delta["usage"]["output_tokens"] == 9
    assert msg_delta["usage"]["cache_read_input_tokens"] == 55
    assert msg_delta["usage"]["cache_creation_input_tokens"] == 5

    # Responses non-stream + stream emit input_tokens_details & output_tokens_details when present
    r_obj = chat_response_to_responses({
        "id": "chatcmpl-r1",
        "model": "deepseek-v4-pro",
        "choices": [{"message": {"role": "assistant", "content": "done"}, "finish_reason": "stop"}],
        "usage": {
            "prompt_tokens": 80,
            "completion_tokens": 30,
            "total_tokens": 110,
            "prompt_tokens_details": {"cached_tokens": 50},
            "completion_tokens_details": {"reasoning_tokens": 18},
        },
    })
    assert r_obj["usage"]["input_tokens_details"] == {"cached_tokens": 50}
    assert r_obj["usage"]["output_tokens_details"] == {"reasoning_tokens": 18}


# ---------------------------------------------------------------------------
# 7. tool_calls without index isolation, non-dict args validation & non-stream retry
# ---------------------------------------------------------------------------

def test_unindexed_parallel_tool_calls_do_not_collide_across_collect_anthropic_and_responses():
    chunks = [
        {"choices": [{"delta": {"tool_calls": [
            {"id": "call_a", "function": {"name": "alpha", "arguments": "{}"}},
            {"id": "call_b", "function": {"name": "beta", "arguments": '{"k":1}'}},
        ]}}]},
        {"choices": [{"delta": {}, "finish_reason": "tool_calls"}]},
    ]

    # 1. _collect_stream
    raw_sse = "".join(f"data: {json.dumps(c)}\n\n" for c in chunks).encode("utf-8") + b"data: [DONE]\n\n"

    class _Resp:
        async def aiter_lines(self):
            for l in raw_sse.decode("utf-8").splitlines():
                yield l

    collected, _ = asyncio.run(converter._collect_stream(_Resp()))  # type: ignore[arg-type]
    tcs = collected["choices"][0]["message"]["tool_calls"]
    assert [(t["id"], t["function"]["name"]) for t in tcs] == [("call_a", "alpha"), ("call_b", "beta")]

    # 2. AnthropicStreamTranslator
    ant = AnthropicStreamTranslator(model="glm-5.3")
    ant_evs = ant.feed_chunk(chunks[0]) + ant.feed_chunk(chunks[1]) + ant.feed_line("data: [DONE]")
    joined_ant = "".join(ant_evs)
    assert "call_a" in joined_ant and "call_b" in joined_ant
    assert "alpha" in joined_ant and "beta" in joined_ant

    # 3. ResponsesStreamConverter
    rc = ResponsesStreamConverter(model="glm-5.3")
    r_evs = rc.feed_chunk(chunks[0]) + rc.feed_chunk(chunks[1]) + rc.finish()
    assert "call_a" in r_evs and "call_b" in r_evs
    assert "alpha" in r_evs and "beta" in r_evs


def test_validate_tool_calls_rejects_non_dict_json_and_nonstream_routes_retry(monkeypatch):
    bad_scalar = [{"id": "c1", "type": "function", "function": {"name": "f", "arguments": "123"}}]
    ok, _ = converter._validate_tool_calls(bad_scalar)
    assert ok is False

    bad_list = [{"id": "c1", "type": "function", "function": {"name": "f", "arguments": "[1]"}}]
    ok2, _ = converter._validate_tool_calls(bad_list)
    assert ok2 is False

    # Non-stream routes should retry on corrupted tool_calls and succeed on attempt 2
    bad_sse = [
        b'data: {"id":"c1","model":"glm-5.3","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"t1","function":{"name":"lookup","arguments":"{\\"q\\":\\""}}]},"finish_reason":"tool_calls"}]}\n\n',
        b"data: [DONE]\n\n",
    ]
    good_sse = [
        b'data: {"id":"c2","model":"glm-5.3","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"t1","function":{"name":"lookup","arguments":"{\\"q\\":\\"ok\\"}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":5,"completion_tokens":5}}\n\n',
        b"data: [DONE]\n\n",
    ]
    monkeypatch.setattr(converter, "_cred", lambda: _DummyCred())

    class _DummyRotator:
        def get_retry_budget(self, model):
            return 2

        def resolve_header_overrides(self, *args, **kwargs):
            return None, None

        def select_account(self, model, **kwargs):
            return "u1", _DummyCred().get_headers()

        def record_failure_and_failover(self, *args, **kwargs):
            return None

    monkeypatch.setattr(converter, "_get_rotator", lambda: _DummyRotator())
    monkeypatch.setattr(converter, "_get_pacer", lambda: None)

    client = TestClient(converter.app, headers={"Host": "127.0.0.1:8787"})

    for path, req_body in (
        ("/v1/chat/completions", {"model": "glm-5.3", "stream": False, "tools": [{"type": "function", "function": {"name": "lookup"}}], "messages": [{"role": "user", "content": "hi"}]}),
        ("/v1/messages", {"model": "glm-5.3", "max_tokens": 64, "stream": False, "tools": [{"name": "lookup", "input_schema": {"type": "object"}}], "messages": [{"role": "user", "content": "hi"}]}),
        ("/v1/responses", {"model": "glm-5.3", "stream": False, "tools": [{"type": "function", "name": "lookup", "parameters": {"type": "object"}}], "input": "hi"}),
    ):
        _install_fake_streams(monkeypatch, [(200, bad_sse), (200, good_sse)])
        resp = client.post(path, json=req_body)
        assert resp.status_code == 200, f"{path} failed: {resp.text}"
        txt = resp.text
        assert '\\"ok\\"' in txt or '"ok"' in txt
