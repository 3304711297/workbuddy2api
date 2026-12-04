"""
tests/test_all_cooldown_429_retry_after.py
全池冷却（单飞探针在途）时三条对话入口必须回 429 + Retry-After，而不是 503
（吸收上游 misakano7545/workbuddy2api-panel `b5f33e82` pool_busy 与 `4f4cd0bf` 的 429 出口）。

上游 #316 的实测：把「忙 / 冷却」报成 503「服务不可用」，标准客户端按服务端故障重试，
3 小时下游重试 660 次、网关只拒了 38 次 —— 重试本身又把探针窗口压满，正反馈。
429 是标准的「过载，稍后重试」语义，客户端会照 Retry-After 退避。

本仓对应形态：所有账号对该模型都在冷却、Half-Open 单飞探针已被别的请求抢到，
后来者拿不到账号（`_select_account_sync` 返回空 headers）。账号没有故障，只是要等探针结果，
所以 Retry-After 取固定短值（探针一次上游往返的量级），而不是冷却剩余时间。

边界：`account_restricted_hold`（11140 连坐暂停）仍是 503 + Retry-After，语义不同
（那是「停手、别重试」，见 tests/test_upstream_restriction_hold.py），本文件不动它。
本仓 `RequestPacer` 是排队而非拒绝（信号量等待），不存在上游的 pool_busy 形态。
"""

import json
import time

import pytest
from starlette.testclient import TestClient

import converter
from converter import CredentialManager, _acquire_probe, _release_probe

MODEL = "glm-5.3"


@pytest.fixture
def all_cooldown_with_probe_inflight(tmp_path, monkeypatch):
    """双账号对该模型全冷却，且单飞探针名额已被别的请求占住 → 后来者必然拿不到账号。"""
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    acc_dir = tmp_path / "workbuddy2api"
    acc_dir.mkdir(parents=True, exist_ok=True)
    (acc_dir / "accounts.json").write_text(
        json.dumps(
            {
                "active_uid": "uid-alpha",
                "accounts": {
                    "uid-alpha": {
                        "auth": {"accessToken": "token-alpha", "expiresAt": int(time.time() * 1000) + 3600000},
                        "account": {"uid": "uid-alpha", "nickname": "阿尔法号"},
                    },
                    "uid-beta": {
                        "auth": {"accessToken": "token-beta", "expiresAt": int(time.time() * 1000) + 3600000},
                        "account": {"uid": "uid-beta", "nickname": "贝塔号"},
                    },
                },
            },
            ensure_ascii=False,
        ),
        encoding="utf-8",
    )
    monkeypatch.setattr(converter, "_ACCOUNT_COOLDOWNS", {})
    monkeypatch.setattr(converter, "_RATE_LIMIT_STATE", {})
    monkeypatch.setattr(converter, "_ACCOUNT_ROTATOR", None)
    monkeypatch.setattr(converter, "_PROBE_INFLIGHT", set())
    converter._reset_restriction_state()  # 连坐暂停闸绝不落下（那是 503 的语义）
    cred = CredentialManager()
    monkeypatch.setitem(converter.CONFIG, "cred", cred)
    monkeypatch.setitem(converter.CONFIG, "rotate_mode", "failover")
    usage_log = tmp_path / "usage.jsonl"
    monkeypatch.setitem(converter.CONFIG, "usage_log", str(usage_log))

    now = time.time()
    with converter._RATE_LIMIT_LOCK:
        # uid-beta 冷却最早到期 = 全冷却分支的唯一探针候选（与既有单飞测试同构）
        converter._ACCOUNT_COOLDOWNS[("uid-alpha", MODEL)] = {
            "code": 6004,
            "resetAtMs": int((now + 600) * 1000),
            "uid": "uid-alpha",
        }
        converter._ACCOUNT_COOLDOWNS[("uid-beta", MODEL)] = {
            "code": 6004,
            "resetAtMs": int((now + 10) * 1000),
            "uid": "uid-beta",
        }
    # 别的请求抢到探针并正在打上游
    assert _acquire_probe("uid-beta", MODEL) is True

    # 前置条件自证：此刻选号必然落空（否则下面的 HTTP 断言全是空过）
    rotator = converter._get_rotator()
    assert rotator.select_account(MODEL) == ("", {})

    yield TestClient(converter.app, headers={"Host": "127.0.0.1:8787"}), usage_log
    _release_probe("uid-beta", MODEL)


def _assert_retry_after(resp):
    assert resp.headers.get("retry-after") == str(converter._ALL_COOLDOWN_RETRY_AFTER_SEC)
    # 探针一次上游往返的量级：固定短值，不能是冷却剩余时间（600s 冷却会让客户端白等）
    assert 0 < converter._ALL_COOLDOWN_RETRY_AFTER_SEC <= 30


def test_chat_completions_returns_429_with_openai_shape(all_cooldown_with_probe_inflight):
    client, _ = all_cooldown_with_probe_inflight
    res = client.post("/v1/chat/completions", json={"model": MODEL, "messages": [{"role": "user", "content": "hi"}]})
    assert res.status_code == 429
    _assert_retry_after(res)
    payload = res.json()
    # OpenAI 形状：不能再被 FastAPI 包成 {"detail": {"error": ...}}（客户端 SDK 读不到 error）
    assert "detail" not in payload
    assert payload["error"]["type"] == "rate_limit_error"
    assert payload["error"]["code"] == "all_accounts_cooldown"
    assert MODEL in payload["error"]["message"]
    assert "单飞探测" in payload["error"]["message"]


def test_anthropic_messages_returns_429_with_anthropic_shape(all_cooldown_with_probe_inflight):
    client, _ = all_cooldown_with_probe_inflight
    res = client.post("/v1/messages", json={"model": MODEL, "max_tokens": 16, "messages": [{"role": "user", "content": "hi"}]})
    assert res.status_code == 429
    _assert_retry_after(res)
    payload = res.json()
    assert payload["type"] == "error"
    assert payload["error"]["type"] == "rate_limit_error"
    assert "单飞探测" in payload["error"]["message"]


def test_responses_returns_429_with_openai_shape(all_cooldown_with_probe_inflight):
    client, _ = all_cooldown_with_probe_inflight
    res = client.post("/v1/responses", json={"model": MODEL, "input": "hi"})
    assert res.status_code == 429
    _assert_retry_after(res)
    payload = res.json()
    assert "detail" not in payload
    assert payload["error"]["type"] == "rate_limit_error"
    assert payload["error"]["code"] == "all_accounts_cooldown"


def test_local_cooldown_429_is_not_counted_as_upstream_429(all_cooldown_with_probe_inflight):
    """本地冷却的 429 没有打到上游，不得写进 usage —— 否则 err429_today 会把本地冷却算成上游 6004。"""
    client, usage_log = all_cooldown_with_probe_inflight
    for path, body in (
        ("/v1/chat/completions", {"model": MODEL, "messages": [{"role": "user", "content": "hi"}]}),
        ("/v1/responses", {"model": MODEL, "input": "hi"}),
    ):
        assert client.post(path, json=body).status_code == 429
    assert not usage_log.exists() or usage_log.read_text(encoding="utf-8").strip() == ""
