"""Black-box HTTP & CLI contracts exercised directly against the compiled `workbuddy2api-core` binary.

Replaces legacy Python-internal endpoint tests after M5 retired `converter.py`:
- CLI safety gate (`--host 0.0.0.0` without key/`--unsafe-expose` fails closed)
- Auth key precedence (`--api-key` CLI > `WORKBUDDY2API_KEY` env > open)
- Security middleware (`OriginGuard`, `LocalHostOnly`, unauthenticated `/health`, OpenAI/Anthropic/Responses 401 shapes)
- Protocol translations (`/v1/chat/completions`, `/v1/messages`, `/v1/responses` + `previous_response_id`)
- Multi-account failover (`--rotate-mode failover` on HTTP 429 before SSE commit) & `11102` fallback headers
- Custom `model_settings.json` (`reasoning_effort` passthrough / override / `disable`)
- SSRF image guard blocking loopback `127.0.0.1` fetches
- Management APIs (`/api/desensitize_check`, `/api/rate_limit`, `/api/usage_summary`, `/api/snapshots`, `/api/checkin/*`)
"""

from __future__ import annotations

import json
import subprocess

from sidecar_harness import (
    MockUpstream,
    SidecarProcess,
    find_sidecar_binary,
    make_isolated_env,
    write_plaintext_accounts,
)


def test_sidecar_cli_non_loopback_without_key_fails_closed(tmp_path):
    bin_path = find_sidecar_binary()
    res = subprocess.run(
        [str(bin_path), "--host", "0.0.0.0", "--port", "0", "--skip-check"],
        env=make_isolated_env(tmp_path),
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=10,
    )
    assert res.returncode != 0
    assert "unsafe-expose" in res.stderr or "api-key" in res.stderr


def test_sidecar_secret_precedence_and_security_guards(tmp_path):
    with MockUpstream() as mock:
        # 1. WORKBUDDY2API_KEY inherited when --api-key not given on CLI
        with SidecarProcess(
            tmp_path,
            upstream_base=mock.base_url,
            env_overrides={"WORKBUDDY2API_KEY": "env-secret-1"},
        ) as proc:
            with proc.client() as c:
                # /health is unauthenticated and reports account credential state
                h = c.get("/health")
                assert h.status_code == 200
                assert h.json() == {"status": "ok", "authenticated": False}

                # Protected routes reject unauthenticated / wrong key
                assert c.get("/v1/models").status_code == 401
                r_anth_401 = c.post(
                    "/v1/messages",
                    json={"model": "claude-sonnet", "messages": [{"role": "user", "content": "hi"}]},
                )
                assert r_anth_401.status_code == 401
                assert r_anth_401.json()["type"] == "error"

                r_resp_401 = c.post(
                    "/v1/responses",
                    json={"model": "glm-5.3", "input": "hi"},
                )
                assert r_resp_401.status_code == 401
                assert "detail" in r_resp_401.json()

                # Valid Bearer & x-api-key pass
                assert c.get("/api/rate_limit", headers={"Authorization": "Bearer env-secret-1"}).status_code == 200
                assert c.get("/v1/models", headers={"x-api-key": "env-secret-1"}).status_code == 200

                # OriginGuard blocks https://evil.com before body/auth
                r_evil = c.post(
                    "/v1/chat/completions",
                    headers={"Origin": "https://evil.com"},
                    content=b"not-json",
                )
                assert r_evil.status_code == 403
                assert r_evil.json()["error"]["type"] == "invalid_origin"

                # LocalHostOnly rejects spoofed Host header
                r_host = c.get("/health", headers={"Host": "evil.example:8787"})
                assert r_host.status_code == 403
                assert r_host.json()["error"]["type"] == "invalid_host"

        # 2. Explicit CLI --api-key overrides inherited WORKBUDDY2API_KEY
        with SidecarProcess(
            tmp_path,
            upstream_base=mock.base_url,
            extra_args=["--api-key", "cli-wins"],
            env_overrides={"WORKBUDDY2API_KEY": "env-loses"},
        ) as proc:
            with proc.client() as c:
                assert c.get("/v1/models", headers={"Authorization": "Bearer env-loses"}).status_code == 401
                assert c.get("/v1/models", headers={"Authorization": "Bearer cli-wins"}).status_code == 200


def test_sidecar_protocols_failover_fallback_ssrf_and_apis(tmp_path):
    app_dir = tmp_path / "workbuddy2api"
    app_dir.mkdir(parents=True, exist_ok=True)
    write_plaintext_accounts(
        app_dir,
        active_uid="u1_bad",
        accounts=[("u1_bad", "tok-429"), ("u2_good", "tok-ok")],
    )
    # Per-model custom settings with disable effort on glm-5.3-flash
    (app_dir / "model_settings.json").write_text(
        json.dumps({"glm-5.3-flash": {"reasoning_effort": "disable"}}),
        encoding="utf-8",
    )

    with MockUpstream() as mock:
        with SidecarProcess(
            tmp_path,
            upstream_base=mock.base_url,
            extra_args=["--api-key", "k-test", "--rotate-mode", "failover", "--rotate-count", "1"],
        ) as proc:
            hdr = {"Authorization": "Bearer k-test"}
            with proc.client() as c:
                # 1. OpenAI SSE stream failovers from u1_bad (429) -> u2_good BEFORE committing header
                r_stream = c.post(
                    "/v1/chat/completions",
                    headers=hdr,
                    json={
                        "model": "glm-5.3",
                        "stream": True,
                        "reasoning_effort": "ultra",
                        "messages": [{"role": "user", "content": "hi"}],
                    },
                )
                assert r_stream.status_code == 200
                assert r_stream.headers["x-workbuddy-active-account"] == "u2_good"
                assert "Mock reply" in r_stream.text
                assert "[DONE]" in r_stream.text
                # Ultra reasoning_effort passed through without whitelist filtering
                last_chat = mock.records["chat"][-1]["body"]
                assert last_chat["reasoning_effort"] == "ultra"

                # 2. Custom model_settings.json reasoning_effort="disable" strips effort & disables thinking
                r_dis = c.post(
                    "/v1/chat/completions",
                    headers=hdr,
                    json={
                        "model": "glm-5.3-flash",
                        "stream": False,
                        "reasoning_effort": "high",
                        "messages": [{"role": "user", "content": "hi"}],
                    },
                )
                assert r_dis.status_code == 200
                dis_body = mock.records["chat"][-1]["body"]
                assert "reasoning_effort" not in dis_body
                assert dis_body.get("chat_template_kwargs") == {"enable_thinking": False}

                # 3. 11102 unauthorized fallback: gpt-5.4 -> deepseek-v4-pro with fallback headers
                r_fb = c.post(
                    "/v1/chat/completions",
                    headers=hdr,
                    json={
                        "model": "gpt-5.4",
                        "stream": False,
                        "messages": [{"role": "user", "content": "hi"}],
                    },
                )
                assert r_fb.status_code == 200
                assert r_fb.headers["x-actual-model"] == "deepseek-v4-pro"
                assert r_fb.headers["x-fallback-reason"] == "11102 unauthorized"
                assert r_fb.json()["choices"][0]["message"]["content"] == "Mock reply"

                # 4. Anthropic /v1/messages (non-stream + SSE)
                r_anth = c.post(
                    "/v1/messages",
                    headers={"x-api-key": "k-test"},
                    json={
                        "model": "claude-sonnet",
                        "stream": False,
                        "messages": [{"role": "user", "content": "hi"}],
                    },
                )
                assert r_anth.status_code == 200
                assert r_anth.json()["type"] == "message"
                assert r_anth.json()["content"]

                r_anth_sse = c.post(
                    "/v1/messages",
                    headers={"x-api-key": "k-test"},
                    json={
                        "model": "claude-sonnet",
                        "stream": True,
                        "messages": [{"role": "user", "content": "hi"}],
                    },
                )
                assert r_anth_sse.status_code == 200
                assert "event: message_start" in r_anth_sse.text
                assert "event: message_stop" in r_anth_sse.text

                # 5. Responses /v1/responses multi-turn continuation + SSE
                r_resp1 = c.post(
                    "/v1/responses",
                    headers=hdr,
                    json={"model": "glm-5.3", "input": "turn 1", "stream": False},
                )
                assert r_resp1.status_code == 200
                resp1_id = r_resp1.json()["id"]

                r_resp2 = c.post(
                    "/v1/responses",
                    headers=hdr,
                    json={
                        "model": "glm-5.3",
                        "previous_response_id": resp1_id,
                        "input": "turn 2",
                        "stream": True,
                    },
                )
                assert r_resp2.status_code == 200
                assert '"type":"response.completed"' in r_resp2.text

                # 6. SSRF guard must block fetching loopback mock URL inside image_url
                mock.reset_records()
                r_ssrf = c.post(
                    "/v1/chat/completions",
                    headers=hdr,
                    json={
                        "model": "glm-5.3",
                        "stream": False,
                        "messages": [
                            {
                                "role": "user",
                                "content": [
                                    {"type": "text", "text": "describe"},
                                    {"type": "image_url", "image_url": {"url": f"{mock.base_url}/secret.png"}},
                                ],
                            }
                        ],
                    },
                )
                assert r_ssrf.status_code == 200
                assert len(mock.records["image_hits"]) == 0, "SSRF guard must block loopback image fetch"

                # 7. Management & checkin endpoints
                assert c.post(
                    "/api/desensitize_check",
                    headers=hdr,
                    json={"messages": [{"role": "system", "content": "Avoid SQL injection"}]},
                ).json()["poisoned"] is True

                rl = c.get("/api/rate_limit", headers=hdr).json()
                assert "u1_bad" in str(rl)
                assert "gpt-5.4" in rl["fallbacks"]

                usage_sum = c.get("/api/usage_summary", headers=hdr).json()
                assert usage_sum["total"] == 100.0
                assert usage_sum["remain"] == 80.0
                assert usage_sum["is_paid_user"] is True
                snaps = c.get("/api/snapshots", headers=hdr)
                assert snaps.status_code == 200
                assert snaps.json()["total"] >= 5
                assert c.get("/api/checkin/status", headers=hdr).json()["ok"] is True
                assert c.post("/api/checkin/claim", headers=hdr).json()["ok"] is True
