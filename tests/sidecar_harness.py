"""Black-box test harness for spawning `workbuddy2api-core` against a local mock upstream."""

from __future__ import annotations

from collections import defaultdict
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import queue
import re
import subprocess
import sys
import threading
import time
import httpx

REPO_ROOT = Path(__file__).resolve().parents[1]
_LISTEN_RE = re.compile(r"http://127\.0\.0\.1:(\d+)")


def find_sidecar_binary() -> Path:
    """Locate the newest compiled `workbuddy2api-core` binary."""
    exe = ".exe" if sys.platform == "win32" else ""
    candidates: list[Path] = [
        REPO_ROOT / "src-tauri" / "target" / "debug" / f"workbuddy2api-core{exe}",
        REPO_ROOT / "src-tauri" / "target" / "release" / f"workbuddy2api-core{exe}",
    ]
    bin_dir = REPO_ROOT / "src-tauri" / "binaries"
    if bin_dir.is_dir():
        candidates.extend(sorted(bin_dir.glob(f"workbuddy2api-core-*{exe}")))
    existing = [p for p in candidates if p.is_file()]
    if not existing:
        raise AssertionError(
            "Compiled workbuddy2api-core binary not found. Run `node scripts/build-sidecar.mjs --dev` first."
        )
    existing.sort(key=lambda p: p.stat().st_mtime, reverse=True)
    return existing[0]


def make_isolated_env(app_root: Path, overrides: dict[str, str | None] | None = None) -> dict[str, str]:
    """Return process env with user dirs pointed to `app_root` and clean `WORKBUDDY*` vars."""
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.startswith(("WORKBUDDY2API_", "CODEBUDDY2OPENAI_", "WORKBUDDY_"))
    }
    root_str = str(app_root)
    for var in ("LOCALAPPDATA", "APPDATA", "USERPROFILE", "HOME", "XDG_DATA_HOME", "XDG_CONFIG_HOME"):
        env[var] = root_str
    if overrides:
        for k, v in overrides.items():
            if v is None:
                env.pop(k, None)
            else:
                env[k] = v
    return env


class MockUpstream:
    """In-memory ThreadingHTTPServer mocking CodeBuddy/WorkBuddy upstream endpoints."""

    def __init__(self) -> None:
        self.records: dict[str, list[dict]] = defaultdict(list)
        self.models: list[str] = ["gpt-6-astra", "gpt-5.4", "deepseek-v4-pro", "glm-5.3"]
        self.checkin_status_code: int = 0
        self.checkin_activity_closed: bool = False
        self.checkin_claim_code: int = 0
        self.lock = threading.Lock()
        self._server: ThreadingHTTPServer | None = None
        self._thread: threading.Thread | None = None

    @property
    def base_url(self) -> str:
        assert self._server is not None
        addr = self._server.server_address
        return f"http://{addr[0]}:{addr[1]}"

    def reset_records(self) -> None:
        with self.lock:
            self.records.clear()

    def _build_handler(self):
        parent = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, format, *args):  # noqa: A002
                return

            def _send_json(self, status: int, payload: dict) -> None:
                raw = json.dumps(payload).encode("utf-8")
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def _send_sse(self, frames: list[str]) -> None:
                raw = "".join(frames).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream; charset=utf-8")
                self.send_header("Cache-Control", "no-cache")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def do_GET(self):  # noqa: N802
                length = int(self.headers.get("Content-Length", "0") or 0)
                if length:
                    self.rfile.read(length)
                if self.path.startswith("/v2/enterprises/personal/models"):
                    with parent.lock:
                        parent.records["models"].append({"path": self.path})
                        models_list = [{"id": mid} for mid in parent.models]
                    self._send_json(200, {"code": 0, "data": {"models": models_list}})
                    return
                if self.path.startswith("/secret.png"):
                    with parent.lock:
                        parent.records["image_hits"].append({"path": self.path})
                    self._send_json(200, {"ok": True})
                    return
                self._send_json(404, {"error": f"unhandled GET {self.path}"})

            def do_POST(self):  # noqa: N802
                length = int(self.headers.get("Content-Length", "0") or 0)
                raw = self.rfile.read(length) if length else b"{}"
                try:
                    body = json.loads(raw.decode("utf-8"))
                except Exception:
                    body = {}

                if self.path == "/v2/chat/completions":
                    auth = self.headers.get("Authorization", "")
                    model = body.get("model", "")
                    with parent.lock:
                        parent.records["chat"].append(
                            {
                                "auth": auth,
                                "model": model,
                                "body": body,
                                "headers": {k.lower(): v for k, v in self.headers.items()},
                            }
                        )
                    if auth == "Bearer tok-429":
                        self._send_json(429, {"code": 6004, "msg": "请求频率过高，请稍后再试"})
                        return
                    if model in ("gpt-5.4", "gpt-6-astra"):
                        self._send_json(
                            400,
                            {
                                "code": 11102,
                                "msg": "this model is only available for authorized users",
                            },
                        )
                        return
                    frames = [
                        f"data: {json.dumps({'id': 'c1', 'model': model, 'choices': [{'index': 0, 'delta': {'reasoning_content': 'step1', 'content': 'Mock reply'}, 'finish_reason': None}]})}\n\n",
                        f"data: {json.dumps({'id': 'c1', 'model': model, 'choices': [{'index': 0, 'delta': {}, 'finish_reason': 'stop'}], 'usage': {'prompt_tokens': 10, 'completion_tokens': 5, 'total_tokens': 15}})}\n\n",
                        "data: [DONE]\n\n",
                    ]
                    self._send_sse(frames)
                    return

                if self.path == "/v2/billing/meter/checkin-activity-status":
                    with parent.lock:
                        parent.records["checkin_status"].append(body)
                    if parent.checkin_activity_closed:
                        self._send_json(
                            200,
                            {"code": 0, "data": {"activityActive": False, "endTime": "2020-01-01T00:00:00Z"}},
                        )
                    else:
                        self._send_json(
                            200,
                            {"code": parent.checkin_status_code, "data": {"activityActive": True, "checkedInToday": False}},
                        )
                    return

                if self.path == "/v2/billing/meter/daily-checkin":
                    with parent.lock:
                        parent.records["checkin_claim"].append(body)
                    self._send_json(200, {"code": parent.checkin_claim_code, "data": {"reward": 100}})
                    return

                if self.path == "/billing/meter/get-user-resource-summary":
                    with parent.lock:
                        parent.records["billing"].append(body)
                    self._send_json(
                        200,
                        {
                            "code": 0,
                            "data": {
                                "IsPaidUser": True,
                                "Packages": [
                                    {
                                        "PackageCode": "pro",
                                        "CycleTotalCapacity": "100",
                                        "CycleRemainCapacity": "80",
                                        "CycleUsedCapacity": "20",
                                    }
                                ],
                            },
                        },
                    )
                    return

                self._send_json(404, {"error": f"unhandled POST {self.path}"})

        return Handler

    def __enter__(self) -> MockUpstream:
        self._server = ThreadingHTTPServer(("127.0.0.1", 0), self._build_handler())
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()
        return self

    def __exit__(self, exc_type, exc, tb) -> None:
        if self._server is not None:
            self._server.shutdown()
            self._server.server_close()
        if self._thread is not None:
            self._thread.join(timeout=3)


class SidecarProcess:
    """Context manager launching `workbuddy2api-core` with isolated storage & logs."""

    def __init__(
        self,
        tmp_dir: Path,
        *,
        upstream_base: str | None = None,
        extra_args: list[str] | None = None,
        env_overrides: dict[str, str | None] | None = None,
    ) -> None:
        self.tmp_dir = tmp_dir
        self.app_dir = tmp_dir / "workbuddy2api"
        self.app_dir.mkdir(parents=True, exist_ok=True)
        self.upstream_base = upstream_base
        self.extra_args = extra_args or []
        self.env_overrides = env_overrides
        self.proc: subprocess.Popen[str] | None = None
        self.port: int | None = None
        self._stderr_lines: list[str] = []
        self._port_q: queue.Queue[int] = queue.Queue()
        self._reader: threading.Thread | None = None

    @property
    def base_url(self) -> str:
        assert self.port is not None
        return f"http://127.0.0.1:{self.port}"

    def client(self, timeout: float = 15.0) -> httpx.Client:
        return httpx.Client(base_url=self.base_url, timeout=timeout, trust_env=False)

    def __enter__(self) -> SidecarProcess:
        bin_path = find_sidecar_binary()
        cmd = [
            str(bin_path),
            "--host",
            "127.0.0.1",
            "--port",
            "0",
            "--skip-check",
            "--usage-log",
            str(self.app_dir / "usage.jsonl"),
            "--snapshots-log",
            str(self.app_dir / "snapshots.jsonl"),
            "--log",
            str(self.app_dir / "converter.log"),
        ]
        if self.upstream_base:
            cmd.extend(["--upstream-base", self.upstream_base])
        cmd.extend(self.extra_args)

        env = make_isolated_env(self.tmp_dir, self.env_overrides)
        self.proc = subprocess.Popen(
            cmd,
            cwd=str(REPO_ROOT),
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
        )

        def _drain():
            assert self.proc is not None and self.proc.stderr is not None
            for line in self.proc.stderr:
                self._stderr_lines.append(line)
                m = _LISTEN_RE.search(line)
                if m:
                    self._port_q.put(int(m.group(1)))

        self._reader = threading.Thread(target=_drain, daemon=True)
        self._reader.start()

        try:
            self.port = self._port_q.get(timeout=10.0)
        except queue.Empty as exc:
            rc = self.proc.poll()
            raise AssertionError(
                f"Sidecar did not emit listening address within 10s (exit={rc}).\nStderr:\n{''.join(self._stderr_lines)}"
            ) from exc

        deadline = time.monotonic() + 8.0
        with httpx.Client(base_url=self.base_url, timeout=2.0, trust_env=False) as c:
            while time.monotonic() < deadline:
                if self.proc.poll() is not None:
                    raise AssertionError(
                        f"Sidecar exited prematurely ({self.proc.returncode}).\nStderr:\n{''.join(self._stderr_lines)}"
                    )
                try:
                    if c.get("/health").status_code == 200:
                        return self
                except httpx.HTTPError:
                    pass
                time.sleep(0.05)
        raise AssertionError(f"Sidecar /health failed to become ready.\nStderr:\n{''.join(self._stderr_lines)}")

    def __exit__(self, exc_type, exc, tb) -> None:
        if self.proc is not None:
            if self.proc.poll() is None:
                self.proc.terminate()
                try:
                    self.proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
                    self.proc.wait(timeout=2)
        if self._reader is not None:
            self._reader.join(timeout=2)


def write_plaintext_accounts(app_dir: Path, *, active_uid: str, accounts: list[tuple[str, str]]) -> None:
    """Write an unencrypted `accounts.json` with valid future `expiresAt` timestamps."""
    exp = int((time.time() + 3600) * 1000)
    data = {
        "active_uid": active_uid,
        "accounts": {
            uid: {
                "auth": {"accessToken": token, "expiresAt": exp},
                "account": {"uid": uid, "nickname": f"Nick-{uid}", "expireAt": "2099-01-01"},
            }
            for uid, token in accounts
        },
    }
    (app_dir / "accounts.json").write_text(json.dumps(data), encoding="utf-8")
