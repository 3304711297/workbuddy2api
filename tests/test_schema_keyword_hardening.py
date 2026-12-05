"""
tests/test_schema_keyword_hardening.py
工具 Schema 关键字类型纠偏契约（吸收上游 niyouqianma/workbuddy2api-hub `140bbd52`）。

同一上游 copilot.tencent.com 的 Go 校验器对错误类型的 JSON Schema 关键字直接返回
400 / code 11129（例如客户端把 minimum 序列化成字符串 "1"、uniqueItems 写成 "true"、
examples 为 null、非字符串 description 等）。
本仓只做纯类型纠偏与递归清理（不引入 11129 错误码分支），且保证合规 Schema 原样不动、幂等。
"""

import copy
import json

import pytest
from starlette.testclient import TestClient

import converter
from converter import _harden_schema_keywords, _harden_tools_schema


def test_harden_schema_keywords_coerces_types_and_cleans_invalid_values():
    raw = {
        "type": "object",
        "description": 123,
        "title": None,
        "additionalProperties": "false",
        "examples": None,
        "enum": "not-a-list",
        "properties": {
            "count": {
                "type": "integer",
                "minimum": "1",
                "maximum": "10.5",
                "multipleOf": "not-a-num",
                "exclusiveMinimum": True,  # 布尔不得被当成数字 1！
            },
            "tags": {
                "type": "array",
                "uniqueItems": "true",
                "minItems": "2",
                "items": {
                    "type": "string",
                    "minLength": "3",
                    "pattern": 999,
                    "deprecated": "false",
                    "nullableField": None,
                },
            },
            "nested": {
                "type": "object",
                "additionalProperties": {
                    "type": "number",
                    "minimum": "0",
                    "readOnly": "true",
                },
            },
        },
        "$defs": {
            "Item": {
                "anyOf": [
                    {"type": "string", "maxLength": "64"},
                    {"type": "null"},
                ]
            }
        },
    }
    snap = copy.deepcopy(raw)
    hardened = _harden_schema_keywords(raw)

    # 不得原地修改入参
    assert raw == snap

    assert hardened["description"] == "123"
    assert "title" not in hardened
    assert hardened["additionalProperties"] is False
    assert "examples" not in hardened
    assert "enum" not in hardened

    cnt = hardened["properties"]["count"]
    assert cnt["minimum"] == 1 and isinstance(cnt["minimum"], int)
    assert cnt["maximum"] == 10.5 and isinstance(cnt["maximum"], float)
    assert "multipleOf" not in cnt
    assert "exclusiveMinimum" not in cnt

    tags = hardened["properties"]["tags"]
    assert tags["uniqueItems"] is True
    assert tags["minItems"] == 2
    assert tags["items"]["minLength"] == 3
    assert tags["items"]["pattern"] == "999"
    assert tags["items"]["deprecated"] is False
    assert "nullableField" not in tags["items"]

    nested_extra = hardened["properties"]["nested"]["additionalProperties"]
    assert nested_extra["minimum"] == 0
    assert nested_extra["readOnly"] is True

    assert hardened["$defs"]["Item"]["anyOf"][0]["maxLength"] == 64

    # 幂等性：再跑一次完全一致
    assert _harden_schema_keywords(hardened) == hardened


def test_harden_schema_leaves_compliant_schema_untouched():
    compliant = {
        "type": "object",
        "description": "Search query",
        "additionalProperties": False,
        "properties": {
            "q": {"type": "string", "minLength": 1, "maxLength": 200},
            "limit": {"type": "integer", "minimum": 1, "maximum": 50},
        },
        "required": ["q"],
    }
    assert _harden_schema_keywords(compliant) == compliant


def test_harden_tools_schema_coerces_function_description_and_parameters():
    tools = [
        {
            "type": "function",
            "function": {
                "name": "search",
                "description": 42,
                "parameters": {
                    "type": "object",
                    "properties": {"limit": {"type": "integer", "minimum": "1"}},
                    "additionalProperties": "true",
                },
            },
        }
    ]
    out = _harden_tools_schema(tools)
    assert out[0]["function"]["description"] == "42"
    assert out[0]["function"]["parameters"]["properties"]["limit"]["minimum"] == 1
    assert out[0]["function"]["parameters"]["additionalProperties"] is True


def test_all_three_endpoints_harden_tools_before_upstream(monkeypatch):
    """三条对话入口（/v1/chat/completions, /v1/messages, /v1/responses）均需对 tools 做类型纠偏。"""
    captured_bodies = []

    class _FakeResp:
        status_code = 200

        async def __aenter__(self):
            return self

        async def __aexit__(self, *exc):
            return False

        async def aiter_lines(self):
            yield 'data: {"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]}'
            yield "data: [DONE]"

    class _FakeClient:
        def stream(self, method, url, headers=None, json=None, timeout=None):
            captured_bodies.append(json)
            return _FakeResp()

    class _DummyCred:
        def get_active_uid(self):
            return "uid-test"

        def get_headers(self):
            return {"Authorization": "Bearer tok", "X-User-Id": "uid-test"}

    class _DummyRotator:
        def resolve_header_overrides(self, model, acct, strat):
            return None, None

        def select_account(self, model, override_uid=None, override_mode=None):
            return "uid-test", {"Authorization": "Bearer tok", "X-User-Id": "uid-test"}

        def get_retry_budget(self, model):
            return 1

    monkeypatch.setattr(converter, "_shared_client", lambda timeout=None: _FakeClient())
    monkeypatch.setitem(converter.CONFIG, "cred", _DummyCred())
    monkeypatch.setattr(converter, "_get_rotator", lambda: _DummyRotator())

    client = TestClient(converter.app, headers={"Host": "127.0.0.1:8787"})

    dirty_schema = {
        "type": "object",
        "properties": {"n": {"type": "integer", "minimum": "1"}},
        "additionalProperties": "false",
    }

    # 1. /v1/chat/completions
    r1 = client.post(
        "/v1/chat/completions",
        json={
            "model": "glm-5.3",
            "stream": False,
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"type": "function", "function": {"name": "f", "parameters": dirty_schema}}],
        },
    )
    assert r1.status_code == 200

    # 2. /v1/messages
    r2 = client.post(
        "/v1/messages",
        json={
            "model": "glm-5.3",
            "max_tokens": 64,
            "stream": False,
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"name": "f", "input_schema": dirty_schema}],
        },
    )
    assert r2.status_code == 200

    # 3. /v1/responses
    r3 = client.post(
        "/v1/responses",
        json={
            "model": "glm-5.3",
            "stream": False,
            "input": "hi",
            "tools": [{"type": "function", "name": "f", "parameters": dirty_schema}],
        },
    )
    assert r3.status_code == 200

    assert len(captured_bodies) == 3
    for idx, b in enumerate(captured_bodies):
        params = b["tools"][0]["function"]["parameters"]
        assert params["properties"]["n"]["minimum"] == 1, f"endpoint {idx} did not coerce minimum"
        assert params["additionalProperties"] is False, f"endpoint {idx} did not coerce additionalProperties"
