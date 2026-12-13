#!/usr/bin/env python3
"""
workbuddy2api — 把 CodeBuddy / WorkBuddy 的订阅暴露成标准 OpenAI 兼容 API。

原理（直连后端，原生 function calling）：
  - 读取本机已登录的 CodeBuddy 桌面端凭据（auth 文件里的 token / uid / enterpriseId）。
  - 直接转发到 CodeBuddy 后端 `https://copilot.tencent.com/v2/chat/completions`。
    该后端本身就是标准 OpenAI chat/completions 协议（含原生 tools / tool_calls / SSE 流式）。
  - 转换器只做两件事：①注入鉴权 header（Authorization / X-User-Id 等）
    ②在本地 /v1/* 与后端 /v2/* 之间做路径映射与透传。
  - token 过期时自动调 `/v2/plugin/auth/token/refresh` 刷新，并回写 auth 文件。

跨平台：自动定位 auth 目录（macOS / Windows / Linux）。
依赖：fastapi + uvicorn + httpx（pip install fastapi "uvicorn[standard]" httpx）。

用法：
  python3 converter.py                       # 默认 127.0.0.1:8787
  python3 converter.py --port 9000
  python3 converter.py --api-key mysecret    # 启用客户端鉴权
"""

from __future__ import annotations

import argparse
import asyncio
import base64
import collections
import datetime
import hmac
import ipaddress
import json
import os
import random
import re
import struct
import sys
import threading
import time
import uuid
import zlib
from pathlib import Path
from contextlib import asynccontextmanager, nullcontext
from contextvars import ContextVar
from typing import Any, Optional
from urllib.parse import urlsplit

import httpx
from fastapi import FastAPI, Header, HTTPException, Request
from fastapi.responses import JSONResponse, StreamingResponse
from starlette.middleware.base import BaseHTTPMiddleware
import uvicorn

import wb_atrest

try:
    from desensitize import desensitize_body, scan_messages
except ImportError:  # 模块缺失时降级为不脱敏
    def desensitize_body(body, roles=("system",)):
        return body

    def scan_messages(messages, roles=("system", "assistant")):
        return []

try:
    from anthropic_compat import (
        translate_anthropic_request,
        translate_openai_response_to_anthropic,
        strip_anthropic_sidecar,
    )
    from anthropic_stream import AnthropicStreamTranslator
except ImportError:
    translate_anthropic_request = None
    translate_openai_response_to_anthropic = None
    strip_anthropic_sidecar = None
    AnthropicStreamTranslator = None

try:
    from responses_compat import (
        responses_request_to_chat,
        ResponsesStreamConverter,
        chat_response_to_responses,
        cache_response_messages,
    )
except ImportError:
    responses_request_to_chat = None
    ResponsesStreamConverter = None
    chat_response_to_responses = None
    cache_response_messages = None

try:
    from deepseek_thinking import inject_thinking, backfill_reasoning_content
except ImportError:
    def inject_thinking(body):
        return body
    def backfill_reasoning_content(body):
        return body

try:
    from responses_projection import project_responses_chat_body
except ImportError:
    def project_responses_chat_body(body):
        return body, {"mode": "none"}

try:
    from request_pacer import RequestPacer
except ImportError:
    RequestPacer = None

try:
    from token_refresher import BackgroundTokenRefresher
except ImportError:
    BackgroundTokenRefresher = None

# ---------------------------------------------------------------------------
# 常量
# ---------------------------------------------------------------------------

BACKEND = "https://copilot.tencent.com"
BACKEND_INTL = "https://www.workbuddy.ai"
DEFAULT_DOMAIN = "www.codebuddy.cn"
INTL_DOMAIN = "www.workbuddy.ai"

# 上游 chat 补全路径（主机按账号区域拼，见 _upstream_url）
UPSTREAM_CHAT_PATH = "/v2/chat/completions"

# 国际版首条消息必须是 system；客户端没给时前置这条最小兜底（口径同 panel 的
# ensureConsoleSystem，措辞刻意中性、不注入任何客户端身份）。
#
# 2026-11-07 吸收 misakano7545 e4e6f5ce（issue #187）：兜底只写**行为约定**，不声明身份。
# 原文案 "You are a helpful assistant." 会在客户端 harness 已有人设时并列出现，模型把它
# 当成外部注入而拒绝执行。上游只校验角色、不校验正文，多写一句身份没有任何收益。
INTL_FALLBACK_SYSTEM = "Follow the user's instructions and respond in the language they use."


def _normalize_domain(domain) -> str:
    """把 domain / URL 归一成小写 hostname（去端口、路径与首尾点）。"""
    value = str(domain or "").strip().lower()
    if not value:
        return ""
    if "://" in value:
        value = urlsplit(value).hostname or ""
    else:
        value = value.split("/", 1)[0]
        if value.count(":") == 1 and value.rsplit(":", 1)[1].isdigit():
            value = value.rsplit(":", 1)[0]
    return value.strip(".")


def _is_intl_domain(domain) -> bool:
    """域名是否属于国际版家族（workbuddy.ai / codebuddy.ai 及其子域）。"""
    host = _normalize_domain(domain)
    return any(host == base or host.endswith("." + base)
               for base in ("workbuddy.ai", "codebuddy.ai"))


def _backend_for_domain(domain) -> str:
    """按账号域名选上游出口：国际版域名走 www.workbuddy.ai，其余走国内站。"""
    return BACKEND_INTL if _is_intl_domain(domain) else BACKEND


def _backend_for_auth(auth: dict | None) -> str:
    """按凭据选上游出口：realm 优先（global=国际版），缺 realm 时回退 domain 判定。"""
    realm = str((auth or {}).get("realm") or "").strip().lower()
    if realm:
        return BACKEND_INTL if realm == "global" else BACKEND
    return _backend_for_domain((auth or {}).get("domain"))


def _upstream_url(path: str, headers: dict | None = None) -> str:
    """按当前账号区域拼上游 URL。

    换号（failover）后**必须重算**：同一个池子里可能同时有国内版与国际版账号，
    拿旧账号的主机去发新账号的 token 会被边缘 401。
    """
    return _backend_for_domain((headers or {}).get("X-Domain")) + path


def _resolve_upstream_url(url: str, headers: dict | None = None) -> str:
    """只对已知上游主机重算区域；自定义 URL（测试/Mock）原样保留。"""
    parts = urlsplit(url)
    known_hosts = {urlsplit(BACKEND).netloc, urlsplit(BACKEND_INTL).netloc}
    if parts.netloc not in known_hosts:
        return url
    path = parts.path or UPSTREAM_CHAT_PATH
    if parts.query:
        path += "?" + parts.query
    return _upstream_url(path, headers)


def _message_content_has_nonempty(content: Any) -> bool:
    """判断消息 content 是否包含非空文本或有效多模态部件（纯空白字符串/空块列表视为无效）。"""
    if isinstance(content, str):
        return bool(content.strip())
    if isinstance(content, list):
        for blk in content:
            if isinstance(blk, str):
                if blk.strip():
                    return True
            elif isinstance(blk, dict):
                btype = str(blk.get("type") or "").strip().lower()
                if btype in ("text", "input_text", "output_text", ""):
                    if str(blk.get("text") or "").strip():
                        return True
                else:
                    return True
        return False
    return bool(content)


def _ensure_intl_system(body: dict, headers: dict | None) -> None:
    """国际版要求首条消息是非空 system，否则上游以 `11-128 first message is not system prompt` 拒绝。

    首条不是 system，或虽为 system 但 content 为空/纯空白时，前置或回填最小兜底 system，绝不覆盖有效 system。
    幂等，可重复调用（换号后按新账号区域再判一次是安全的）；国内版不做任何改写。
    """
    if _backend_for_domain((headers or {}).get("X-Domain")) != BACKEND_INTL:
        return
    messages = body.get("messages")
    if not isinstance(messages, list) or not messages:
        return
    first = messages[0]
    if isinstance(first, dict) and str(first.get("role") or "").strip().lower() == "system":
        if _message_content_has_nonempty(first.get("content")):
            return
        body["messages"] = [{**first, "content": INTL_FALLBACK_SYSTEM}, *messages[1:]]
        return
    body["messages"] = [{"role": "system", "content": INTL_FALLBACK_SYSTEM}, *messages]


# ---------------------------------------------------------------------------
# 平台相关：定位 auth 目录与 WSL 宿主穿透
# ---------------------------------------------------------------------------

def _is_wsl() -> bool:
    """检测当前是否运行在 WSL (Windows Subsystem for Linux) 环境下。"""
    if sys.platform != "linux":
        return False
    if os.environ.get("WSL_DISTRO_NAME") or os.environ.get("WSL_INTEROP"):
        return True
    try:
        proc_ver = Path("/proc/version").read_text(encoding="utf-8", errors="ignore").lower()
        return "microsoft" in proc_ver or "wsl" in proc_ver
    except Exception:
        return False


def _wsl_win_local_appdata() -> list[Path]:
    """在 WSL 下探测宿主 Windows 的 AppData/Local 候选目录。"""
    results: list[Path] = []
    users_root = Path("/mnt/c/Users")
    if not users_root.is_dir():
        return results

    # 1. 优先尝试与当前 Linux 用户名同名的 Windows 用户目录（默认安全策略）
    import getpass
    try:
        cur_user = getpass.getuser()
        c = users_root / cur_user / "AppData" / "Local"
        if c.is_dir():
            results.append(c)
    except Exception:
        pass

    # 2. 遍历 /mnt/c/Users：仅在显式开启 --scan-all-users 时执行，防多用户机器跨用户误读他人凭据
    if CONFIG.get("scan_all_users"):
        ignore = {"public", "default", "default user", "all users", "desktop.ini"}
        try:
            for entry in users_root.iterdir():
                if entry.name.lower() not in ignore and not entry.name.startswith("."):
                    local = entry / "AppData" / "Local"
                    if local.is_dir() and local not in results:
                        results.append(local)
        except Exception:
            pass
    return results


def auth_dirs() -> list[Path]:
    home = Path.home()
    plat = sys.platform
    if plat == "darwin":
        return [home / "Library" / "Application Support" / "CodeBuddyExtension" / "Data" / "Public" / "auth"]
    if plat == "win32":
        local = Path(os.environ.get("LOCALAPPDATA", home / "AppData" / "Local"))
        return [local / "CodeBuddyExtension" / "Data" / "Public" / "auth"]
    xdg = Path(os.environ.get("XDG_DATA_HOME", home / ".local" / "share"))
    dirs = [xdg / "CodeBuddyExtension" / "Data" / "Public" / "auth"]

    # WSL 环境或显式开启 --wsl：自动追加宿主 Windows 桌面端的凭据目录
    if _is_wsl() or CONFIG.get("wsl"):
        for win_local in _wsl_win_local_appdata():
            candidate = win_local / "CodeBuddyExtension" / "Data" / "Public" / "auth"
            if candidate not in dirs:
                dirs.append(candidate)

    return dirs


def _accounts_file() -> Path:
    """accounts.json 路径，与桌面端 Rust local_app_dir() 同源（优先 workbuddy2api，回退兼容 codebuddy2openai）。"""
    base = os.environ.get("LOCALAPPDATA")
    if base:
        wb = Path(base) / "workbuddy2api" / "accounts.json"
        if wb.is_file():
            return wb
        cb = Path(base) / "codebuddy2openai" / "accounts.json"
        if cb.is_file():
            return cb
        return wb

    if sys.platform == "win32":
        home_local = Path.home() / "AppData" / "Local"
        wb = home_local / "workbuddy2api" / "accounts.json"
        if wb.is_file():
            return wb
        cb = home_local / "codebuddy2openai" / "accounts.json"
        if cb.is_file():
            return cb
        return wb

    # Linux / WSL
    local_wb = Path.home() / ".local" / "share" / "workbuddy2api" / "accounts.json"
    local_cb = Path.home() / ".local" / "share" / "codebuddy2openai" / "accounts.json"
    if local_wb.is_file():
        return local_wb
    if local_cb.is_file():
        return local_cb

    if _is_wsl() or CONFIG.get("wsl"):
        for win_local in _wsl_win_local_appdata():
            wb = win_local / "workbuddy2api" / "accounts.json"
            if wb.is_file():
                return wb
            cb = win_local / "codebuddy2openai" / "accounts.json"
            if cb.is_file():
                return cb

    return local_wb


def _env_compat(suffix: str, default: str = "") -> str:
    """读取环境变量，新名 WORKBUDDY2API_<suffix> 优先，回退旧名 CODEBUDDY2OPENAI_<suffix>。

    项目改名后仍兼容既有用户环境变量，避免升级后行为静默变化。
    """
    v = os.environ.get(f"WORKBUDDY2API_{suffix}")
    if v is None or v == "":
        v = os.environ.get(f"CODEBUDDY2OPENAI_{suffix}")
    return v if v not in (None, "") else default


def _safe_int(v, default: int) -> int:
    """任意值 → int，非法/缺失回退 default（启动与请求路径数值解析统一入口）。"""
    if isinstance(v, bool):
        return default
    try:
        return int(v)
    except (TypeError, ValueError):
        return default


def _safe_float(v, default: float) -> float:
    if isinstance(v, bool):
        return default
    try:
        return float(v)
    except (TypeError, ValueError):
        return default


def _env_int(suffix: str, default: int) -> int:
    raw = _env_compat(suffix, "")
    if raw in (None, ""):
        return default
    v = _safe_int(raw, default)
    if v == default and str(raw) != str(default):
        sys.stderr.write(f"[workbuddy2api] 环境变量 {suffix}={raw!r} 非法，回退默认值 {default}\n")
    return v


def _env_float(suffix: str, default: float) -> float:
    raw = _env_compat(suffix, "")
    if raw in (None, ""):
        return default
    v = _safe_float(raw, default)
    if v == default and str(raw) != str(default):
        sys.stderr.write(f"[workbuddy2api] 环境变量 {suffix}={raw!r} 非法，回退默认值 {default}\n")
    return v


# ---------------------------------------------------------------------------
# 出站 User-Agent 与 请求体防护 (借鉴开源生态优秀实践)
# ---------------------------------------------------------------------------

# 官方客户端标准 User-Agent (参考 ardeyouxipianyi/workbuddy2api-intl 与 turbomind66/workbuddy2api-python)
DEFAULT_UA_CN = "CLI/2.63.2 CodeBuddy/2.63.2"
DEFAULT_UA_INTL = "WorkBuddy/5.5.2 WorkBuddy AI/5.5.2 CLI/5.5.2"


def _get_user_agent(domain: str | None = None) -> str:
    """获取出站 User-Agent：优先读取环境变量覆盖，否则按 domain 仿真官方客户端。"""
    env_ua = _env_compat("USER_AGENT", "")
    if env_ua:
        return env_ua.strip()
    if _is_intl_domain(domain):
        return DEFAULT_UA_INTL
    return DEFAULT_UA_CN


USER_AGENT = _get_user_agent()

# 请求体大小限制（防大包与内存拖垮，参考 linguo2625469/workbuddy2api-panel）
# 默认 16MB，可通过 WORKBUDDY2API_MAX_BODY_MB 环境变量自定义
MAX_BODY_MB = _env_float("MAX_BODY_MB", 16.0)
MAX_BODY_BYTES = int(MAX_BODY_MB * 1024 * 1024)

# 远程多模态图片下载上限（防 SSRF 与内存放大：单图默认 8MB）
# 可通过 WORKBUDDY2API_MAX_IMAGE_MB 自定义；设为 0 表示禁用远程图片下载
MAX_IMAGE_MB = _env_float("MAX_IMAGE_MB", 8.0)
MAX_IMAGE_BYTES = int(MAX_IMAGE_MB * 1024 * 1024)


def _app_settings_file() -> Path:
    """桌面端 settings.json 路径（与 Rust local_app_dir() 同源）。"""
    base = os.environ.get("LOCALAPPDATA")
    if base:
        return Path(base) / "workbuddy2api" / "settings.json"
    if sys.platform == "win32":
        return Path.home() / "AppData" / "Local" / "workbuddy2api" / "settings.json"
    return Path.home() / ".local" / "share" / "workbuddy2api" / "settings.json"


_settings_sig: tuple[float, int] = (0.0, 0)
_settings_cache: dict = {}


def load_app_settings(force: bool = False) -> dict:
    """热读桌面端 settings.json（按 mtime+size 签名缓存）。

    GUI 修改调度策略后无需重启内核即可生效：每次取用前比对签名，
    文件未变则走缓存，避免每请求都读盘。
    """
    global _settings_sig, _settings_cache
    p = _app_settings_file()
    try:
        st = p.stat()
    except OSError:
        _settings_sig = (0.0, 0)
        _settings_cache = {}
        return {}
    sig = (st.st_mtime, st.st_size)
    if not force and sig == _settings_sig and _settings_cache:
        return _settings_cache
    try:
        data = json.loads(p.read_text(encoding="utf-8-sig"))
        if isinstance(data, dict):
            _settings_cache = data
            _settings_sig = sig
    except Exception as e:
        _log(f"读取 settings.json 失败，沿用上次配置：{e}", level="debug")
    return _settings_cache


def _load_active_session(cfg: dict) -> tuple[str, dict]:
    """从 accounts.json 结构中取活跃账号会话，返回 (uid, session)。

    结构不符/缺失时抛 ValueError（消息即对外 error 文案）。
    accounts.json 形如 {"active_uid": "<uid>", "accounts": {"<uid>": {auth:{...}, account:{...}}}}。
    """
    active_uid = cfg.get("active_uid") or ""
    accounts = cfg.get("accounts")
    if not active_uid or not isinstance(accounts, dict):
        raise ValueError("accounts.json 缺少 active_uid 或 accounts 结构")
    session = accounts.get(active_uid)
    if not isinstance(session, dict):
        raise ValueError(f"accounts.json 中不存在活跃账号 {active_uid} 的会话")
    return active_uid, _decrypt_session_at_rest(session)


def _decrypt_session_at_rest(session: dict) -> dict:
    """把桌面端 `$wbEncrypted` 信封字段就地解密（明文原样返回）。

    新版客户端把 token / nickname 存成 AES-256-GCM 信封（见 wb_atrest.py）。
    不处理时整个字典会被当成 token 拼进 Authorization 头 → 上游 401。
    失败只记日志后向上抛，让调用方给出可行动报错，而不是把信封发给上游。
    """
    try:
        return wb_atrest.decrypt_session_secrets(session)
    except wb_atrest.AtRestError as exc:
        _log(f"桌面端加密凭据解密失败：{exc}")
        raise RuntimeError(f"桌面端加密凭据解密失败：{exc}") from exc


def _auth_is_expired(auth: dict) -> bool:
    """纯函数：auth 是否过期（提前 60s；缺 expiresAt 视为过期，与 _is_expired 同口径）。"""
    expires_at = (auth or {}).get("expiresAt") or 0
    return time.time() * 1000 >= (expires_at - 60_000)


def _auth_still_valid_now(auth: dict) -> bool:
    """判断 accessToken 真实是否尚未到期（不含 60s 提前刷新缓冲），供瞬态刷新失败时宽限沿用。"""
    if not isinstance(auth, dict):
        return False
    if not (auth.get("token") or auth.get("accessToken")):
        return False
    try:
        exp_ms = float(auth.get("expiresAt") or 0)
    except (TypeError, ValueError):
        return False
    return exp_ms > time.time() * 1000


def _get_credential_readiness(session: dict) -> int:
    """评估会话的凭据可用性等级（数字越小越优先）：
    0: READY_INSTANT: access token 有效且未过期（无需即时网络调用）
    1: READY_REFRESHABLE / UNKNOWN: 处于刷新窗口或无 auth 显式声明（向下兼容纯额度 mock）
    2: UNREADY: 已明确吊销/失效、或 access token 缺失且无有效 refreshToken
    """
    if not isinstance(session, dict):
        return 1
    auth = session.get("auth")
    if not isinstance(auth, dict) or not auth:
        return 1

    if auth.get("invalidReason"):
        return 2

    token = auth.get("token") or auth.get("accessToken")
    refresh_token = auth.get("refreshToken")
    now_ms = time.time() * 1000

    if token and not _auth_is_expired(auth):
        return 0

    if refresh_token:
        ref_exp = auth.get("refreshExpiresAt") or auth.get("refresh_expires_at") or 0
        try:
            ref_exp_ms = float(ref_exp)
            if ref_exp_ms > 0 and now_ms >= ref_exp_ms:
                return 2
        except (ValueError, TypeError):
            pass
        return 1

    return 2


_accounts_cache: tuple[str, dict[str, dict]] = ("", {})
_accounts_sig: tuple[float, int] = (0.0, 0)
_accounts_token_fp: dict[str, tuple[str, str]] = {}


_ACCOUNTS_FILE_LOCK = threading.RLock()


def _session_token_fp(sess: dict) -> tuple[str, str]:
    auth = sess.get("auth") if isinstance(sess, dict) else None
    if not isinstance(auth, dict):
        return ("", "")
    at = auth.get("accessToken") if auth.get("accessToken") is not None else auth.get("token")
    rt = auth.get("refreshToken")
    return (
        at if isinstance(at, str) else json.dumps(at, sort_keys=True, ensure_ascii=False),
        rt if isinstance(rt, str) else json.dumps(rt, sort_keys=True, ensure_ascii=False),
    )


def _accounts_file_is_managed() -> bool:
    """判断 accounts.json 是否已存在且为合法的多账号清单结构（哪怕账号列表已被删空）。"""
    acc_path = _accounts_file()
    if not acc_path.is_file():
        return False
    try:
        cfg = json.loads(acc_path.read_text(encoding="utf-8-sig"))
        return isinstance(cfg, dict) and isinstance(cfg.get("accounts"), dict)
    except Exception:
        return False


def _atomic_write_json(target: Path, data: dict) -> None:
    """线程/进程安全的原子写 JSON（唯一临时文件 + os.replace）。"""
    tmp = target.with_name(f"{target.name}.{os.getpid()}.{threading.get_ident()}.tmp")
    try:
        with open(tmp, "w", encoding="utf-8") as f:
            json.dump(data, f, ensure_ascii=False, indent=2)
        os.replace(tmp, target)
    except Exception:
        try:
            tmp.unlink(missing_ok=True)
        except OSError:
            pass
        raise


def _read_all_accounts(force: bool = False) -> tuple[str, dict[str, dict]]:
    """读取 accounts.json 中的活跃 UID 与所有账号字典（按 mtime+size 签名缓存）。"""
    global _accounts_sig, _accounts_cache
    with _ACCOUNTS_FILE_LOCK:
        acc_path = _accounts_file()
        try:
            st = acc_path.stat()
        except OSError:
            _accounts_sig = (0.0, 0)
            _accounts_cache = ("", {})
            _accounts_token_fp.clear()
            return "", {}
        sig = (st.st_mtime, st.st_size)
        if not force and sig == _accounts_sig and _accounts_cache[1]:
            return _accounts_cache
        try:
            cfg = json.loads(acc_path.read_text(encoding="utf-8-sig"))
            active_uid = cfg.get("active_uid") or ""
            accounts = cfg.get("accounts") or {}
            if isinstance(accounts, dict):
                # 若同 uid 的 accessToken 或 refreshToken 发生更换（重登或刷新成功），清除其 14015 account_fault 冷却
                relogged_uids: set[str] = set()
                next_fp: dict[str, tuple[str, str]] = {}
                for u, sess in accounts.items():
                    fp = _session_token_fp(sess)
                    next_fp[u] = fp
                    prev_fp = _accounts_token_fp.get(u)
                    if prev_fp is not None and prev_fp != fp and (fp[0] or fp[1]):
                        relogged_uids.add(u)
                _accounts_token_fp.clear()
                _accounts_token_fp.update(next_fp)
                if relogged_uids:
                    with _RATE_LIMIT_LOCK:
                        stale = [
                            k for k, entry in _ACCOUNT_COOLDOWNS.items()
                            if k[0] in relogged_uids and isinstance(entry, dict) and entry.get("kind") == "account_fault"
                        ]
                        for k in stale:
                            _ACCOUNT_COOLDOWNS.pop(k, None)
                _accounts_cache = (active_uid, accounts)
                _accounts_sig = sig
        except Exception:
            pass
        return _accounts_cache


def _set_active_account(target_uid: str) -> bool:
    """原子更新 accounts.json 的 active_uid。"""
    global _accounts_sig
    with _ACCOUNTS_FILE_LOCK:
        acc_path = _accounts_file()
        if not acc_path.is_file():
            return False
        try:
            cfg = json.loads(acc_path.read_text(encoding="utf-8-sig"))
            if target_uid not in cfg.get("accounts", {}):
                return False
            cfg["active_uid"] = target_uid
            _atomic_write_json(acc_path, cfg)
            _accounts_sig = (0.0, 0)
            return True
        except Exception as e:
            _log(f"切换 active_uid 失败: {e}")
            return False


def _is_valid_auth_json(path: Path) -> bool:
    """校验文件为合法 JSON 且包含凭据特征键（auth 或 accessToken 或 token）。"""
    try:
        content = path.read_text(encoding="utf-8-sig", errors="ignore").strip()
        if content.startswith("{") and content.endswith("}"):
            data = json.loads(content)
            if isinstance(data, dict) and ("auth" in data or "accessToken" in data or "token" in data):
                return True
    except Exception:
        pass
    return False


def find_auth_file() -> Path | None:
    """定位可用凭据 .info 文件。

    安全收紧策略（防误读/覆写官方或无关 .info 文件）：
    1. 优先使用桌面客户端同步维护的 `workbuddy-desktop.info`（需校验有效性）；
    2. 严格跳过以 `.` 或 `_` 开头的隐藏文件，以及结尾为 `.tmp` / `.bak` 的文件；
    3. 校验文件为有效 JSON 且包含凭据特征键（auth 或 accessToken），
       避免将非凭据 dump 或官方内部状态文件当作凭据加载。
    """
    for d in auth_dirs():
        if d.is_dir():
            desktop_info = d / "workbuddy-desktop.info"
            if desktop_info.is_file() and _is_valid_auth_json(desktop_info):
                return desktop_info
            for f in sorted(d.glob("*.info")):
                name = f.name
                if name.startswith((".", "_")) or name.endswith((".tmp", ".bak")):
                    continue
                if _is_valid_auth_json(f):
                    return f
    return None


def init_cred() -> None:
    """初始化全局凭据管理器 CONFIG['cred']。

    数据源优先级：accounts.json（多账号真源）→ legacy .info（兼容回退）。
    即使 find_auth_file() 返回 None（纯新环境、仅桌面端 OAuth 登录写入 accounts.json），
    只要 accounts.json 存在且含有效活跃会话，仍会构造 CredentialManager，
    避免服务启动后所有请求直接 503。
    """
    af = find_auth_file()
    try:
        CONFIG["cred"] = CredentialManager(af)
    except Exception as e:  # 凭据不可读时不阻断启动，交由 /health 与请求层按需报错
        _log(f"凭据初始化失败：{e}")
        CONFIG["cred"] = None


# ---------------------------------------------------------------------------
# 设备风控头提供器（X-Device-Token，借鉴 xiaofan6ya/workbuddy2api，MIT License）
#
# 背景：WorkBuddy 桌面端给签到/对话等敏感请求注入 Turing Shield SDK 生成的
# `X-Device-Token`；缺失时上游风控可能识别为「非真实客户端」。本实现通过
# 仓库根的 turing_helper.js（Node）调用桌面端自带 SDK 原生模块取 token：
#   1. helper 自动发现本机 WorkBuddy 安装位置（不写死路径，支持环境变量覆盖）
#   2. 取不到/SDK 不可用时优雅降级为不带该头，绝不阻塞主流程
#   3. 进程内缓存 10 分钟（设备 token 长期有效，helper 内部另有磁盘缓存+旧值兜底）
# ---------------------------------------------------------------------------

_TURING_TOKEN_CACHE: Optional[str] = None
_TURING_TOKEN_AT: float = 0.0
_TURING_TTL_SEC = 600.0
# 失败负缓存：helper 失败后 60s 内不再 fork 子进程（SDK 缺失时每请求 fork 代价大）
_TURING_FAIL_AT: float = 0.0
_TURING_FAIL_BACKOFF_SEC = 60.0


def _find_node_runtime() -> str:
    """定位可用的 node 运行时：系统 PATH → WorkBuddy managed node → 裸 'node'。"""
    import shutil

    exe = shutil.which("node")
    if exe:
        return exe
    # WorkBuddy 桌面端自带 managed node（GUI.for.Cores 风格工作区）
    base = Path(os.environ.get("LOCALAPPDATA", "")) / ".workbuddy" / "binaries" / "node"
    for cand in (base / "node.exe", base / "workspace" / "node.exe"):
        if cand.is_file():
            return str(cand)
    return "node"


def _get_turing_device_token() -> Optional[str]:
    """取得设备风控 token（进程内缓存 10 分钟）；任何失败返回 None，不抛异常。"""
    global _TURING_TOKEN_CACHE, _TURING_TOKEN_AT, _TURING_FAIL_AT
    now = time.time()
    if _TURING_TOKEN_CACHE is not None and (now - _TURING_TOKEN_AT) < _TURING_TTL_SEC:
        return _TURING_TOKEN_CACHE
    if _TURING_TOKEN_CACHE is None and (now - _TURING_FAIL_AT) < _TURING_FAIL_BACKOFF_SEC:
        return None  # 负缓存：上次失败不久，不再重复 fork 子进程
    try:
        helper = Path(__file__).resolve().parent / "turing_helper.cjs"
        if not helper.is_file():
            return None
        import subprocess

        node = _find_node_runtime()
        # 短超时：SDK 联网取 token 正常 1~3s，异常时尽快放弃不拖累请求
        proc = subprocess.run(
            [node, str(helper)],
            capture_output=True, timeout=20,
            creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
        )
        if proc.returncode != 0:
            _TURING_FAIL_AT = now
            return None
        data = json.loads(proc.stdout.decode("utf-8", "replace").strip())
        token = (data.get("token") or "").strip()
        if not token:
            _TURING_FAIL_AT = now
            return None
        _TURING_TOKEN_CACHE = token
        _TURING_TOKEN_AT = now
        return token
    except Exception as exc:
        _TURING_FAIL_AT = now
        _log(f"获取 device token 失败（优雅降级为不带 X-Device-Token）: {exc}")
        return None


# ---------------------------------------------------------------------------
# Auth 凭据管理（读 + 自动刷新 + 回写）
# ---------------------------------------------------------------------------

def _refresh_dead_kind(data) -> str:
    """把 refresh 失败的上游原文归成短标签，供日志与报错文案区分「死法」。

    借鉴 misakano7545/workbuddy2api-panel `369526f1`（其 issue #296）：上游对「真被吊销」
    （`invalid_grant: refresh token revoked`，平台批量清 session，重登即恢复）与「网关层直接回 HTML 页」
    （边缘拦截，RT 可能还活着）共用同一个 12153 信封，运维动作正好相反，只有原文能分开。
    标签只进文案与日志，不进状态机、不改任何惩罚逻辑。
    """
    if isinstance(data, str):
        text = data.lower()
    else:
        try:
            text = json.dumps(data, ensure_ascii=False).lower()
        except (TypeError, ValueError):
            text = str(data).lower()
    for needle, kind in (
        ("revoked", "revoked"),
        ("expired", "expired"),
        ("invalid_grant", "invalid_grant"),
        ("12153", "12153"),
        ("<html", "gateway_html"),
    ):
        if needle in text:
            return kind
    return "non_json" if isinstance(data, str) else "unknown"


def _refresh_failure_detail(status: int, data) -> str:
    """refresh 失败的可行动文案：HTTP 状态 + 死法标签 + 上游原文（两处刷新路径共用）。

    非字典（网关回的 HTML 页、JSON 数组）不能直接 `.get`——旧实现会 AttributeError，
    文案里什么都看不出来。原文截断，避免把整页 HTML 写进日志。
    """
    if isinstance(data, dict):
        return f"HTTP {status}，code={data.get('code')}，kind={_refresh_dead_kind(data)}：{data.get('msg', data)}"
    shape = "非 JSON 响应" if isinstance(data, str) else "响应不是 JSON 对象"
    return f"HTTP {status}，kind={_refresh_dead_kind(data)}（{shape}）：{_truncate(_sanitize_log_text(str(data)), 120)}"


def _is_definitive_refresh_dead(status: int, data) -> bool:
    """仅当上游返回结构化 JSON 明确判定凭据吊销/失效/12153 时返回 True。

    网关边缘 HTML 拦截（kind=gateway_html）与非 JSON 异常返回 False，避免误判为永久失效。
    """
    if not isinstance(data, dict):
        return False
    if data.get("code") == 0 and data.get("data"):
        return False
    kind = _refresh_dead_kind(data)
    return kind in ("revoked", "expired", "invalid_grant", "12153") or status == 401


def _set_account_invalid_reason(uid: str, detail: str | None) -> bool:
    """向真源 accounts.json 的对应账号写入或清除 auth.invalidReason。"""
    if not uid:
        return False
    global _accounts_sig
    with _ACCOUNTS_FILE_LOCK:
        acc_path = _accounts_file()
        if not acc_path.is_file():
            return False
        try:
            cfg = json.loads(acc_path.read_text(encoding="utf-8-sig"))
            accounts = cfg.get("accounts")
            if not isinstance(accounts, dict) or uid not in accounts or not isinstance(accounts[uid], dict):
                return False
            auth = accounts[uid].get("auth")
            if not isinstance(auth, dict):
                if detail is None:
                    return False
                auth = {}
                accounts[uid]["auth"] = auth
            if detail is None:
                if "invalidReason" not in auth:
                    return False
                auth.pop("invalidReason", None)
            else:
                if auth.get("invalidReason") == detail:
                    return False
                auth["invalidReason"] = detail
            _atomic_write_json(acc_path, cfg)
            _accounts_sig = (0.0, 0)
            _read_all_accounts(force=True)
            return True
        except Exception as exc:
            _log(f"更新账号 invalidReason 失败: {exc}", level="debug")
            return False


class CredentialManager:
    """从 auth 文件或 accounts.json 读取凭据；token 临近过期时自动刷新并回写。"""

    def __init__(self, path: Path | None = None):
        self.path = path
        self._lock = threading.Lock()
        self._cached: dict | None = None
        self._mtime: float = 0.0
        self._uid_refresh_locks: dict[str, threading.Lock] = {}

    def _get_uid_refresh_lock(self, uid: str) -> threading.Lock:
        with self._lock:
            if uid not in self._uid_refresh_locks:
                self._uid_refresh_locks[uid] = threading.Lock()
            return self._uid_refresh_locks[uid]

    def _read_raw(self) -> dict:
        # 优先从 accounts.json 读取当前活跃会话（与桌面端多账号状态无缝对齐）
        acc_path = _accounts_file()
        if acc_path.is_file():
            cfg = None
            try:
                cfg = json.loads(acc_path.read_text(encoding="utf-8-sig"))
            except Exception:
                cfg = None
            if isinstance(cfg, dict) and isinstance(cfg.get("accounts"), dict):
                try:
                    _, session = _load_active_session(cfg)
                except ValueError as exc:
                    raise RuntimeError(f"无可用凭据：{exc}（已阻止回退读取遗留 .info）") from exc
                if session and isinstance(session, dict):
                    return session
                raise RuntimeError("无可用凭据：accounts.json 中暂无可用活跃会话")
        # 回退：仅当 accounts.json 不存在或非多账号清单结构时从 .info 凭据文件读取
        if not self.path:
            raise RuntimeError(
                "无可用凭据：accounts.json 缺少有效活跃会话，且未找到 legacy .info 文件"
            )
        with open(self.path, "r", encoding="utf-8-sig") as f:
            return _decrypt_session_at_rest(json.load(f))

    def _load_if_stale(self):
        """若 accounts.json 或 auth 文件 mtime 变了（外部刷新或切换账号），重新加载缓存。"""
        mtimes = []
        try:
            acc_path = _accounts_file()
            if acc_path.is_file():
                mtimes.append(acc_path.stat().st_mtime)
        except OSError:
            pass
        try:
            if self.path and self.path.is_file():
                mtimes.append(self.path.stat().st_mtime)
        except OSError:
            pass
        mt = max(mtimes) if mtimes else 0.0
        if self._cached is None or mt != self._mtime:
            self._cached = self._read_raw()
            self._mtime = mt

    def _session(self) -> dict:
        self._load_if_stale()
        if self._cached is None:
            raise RuntimeError(f"无法读取 auth 凭据（accounts.json 与 .info 均不可用，path={self.path}）")
        return self._cached

    def get_active_session(self) -> dict:
        """获取当前活跃会话字典（包含 auth 与 account 节点）。"""
        if self._is_expired():
            with self._lock:
                if self._is_expired():  # 二次确认：等待锁期间可能已被刷新
                    self._refresh_or_grace()
        with self._lock:
            return self._session()

    def peek_active_session(self) -> dict:
        """只读查看当前活跃会话字典，不触发被动同步网络刷新。"""
        with self._lock:
            return self._session()

    def _is_expired(self) -> bool:
        return _auth_is_expired((self._session().get("auth") or {}))

    def _save_tokens(self, arg1: dict, arg2: dict | None = None):
        """明确 accounts.json 为真源，.info 为兼容镜像。
        若 accounts.json 存在，必须成功写回；写失败时中止提交流程，防止脏状态。
        """
        if arg2 is not None:
            s, new_auth = arg1, arg2
        else:
            new_auth = arg1
            s = self._session()
        s_candidate = dict(s)
        s_candidate["auth"] = new_auth

        # 优先绑定当前 session 的 immutable UID，杜绝在途刷新完成时 active_uid 被切换导致的串号覆写
        target_uid = str((s.get("account") or {}).get("uid") or "")
        current_active = None

        # 1. 明确 accounts.json 为真源：若 accounts.json 存在，必须成功写回，失败抛异常阻断提交
        with _ACCOUNTS_FILE_LOCK:
            acc_path = _accounts_file()
            if acc_path.is_file():
                try:
                    cfg = json.loads(acc_path.read_text(encoding="utf-8-sig"))
                    accounts = cfg.get("accounts") or {}
                    active_uid = cfg.get("active_uid")
                    current_active = active_uid
                    write_uid = target_uid if (target_uid and target_uid in accounts) else active_uid
                    if not write_uid or write_uid not in accounts:
                        raise ValueError(f"accounts.json 缺少目标账号 (target={target_uid}, active={active_uid})")
                    accounts[write_uid]["auth"] = new_auth
                    _atomic_write_json(acc_path, cfg)
                    global _accounts_sig
                    _accounts_sig = (0.0, 0)
                except Exception as e:
                    _log(f"写入 accounts.json 失败：{e}")
                    raise RuntimeError(f"写入真源 accounts.json 失败：{e}") from e

        # 2. .info 为兼容镜像：回写单文件凭据
        if self.path:
            try:
                tmp = self.path.with_suffix(self.path.suffix + ".tmp")
                with open(tmp, "w", encoding="utf-8") as f:
                    json.dump(s_candidate, f, ensure_ascii=False, indent=2)
                os.replace(tmp, self.path)
            except Exception as e:
                _log(f"写入 .info 兼容镜像失败：{e}", level="debug")

        s["auth"] = new_auth
        if current_active and target_uid and current_active != target_uid:
            self._cached = None
        else:
            self._cached = s
        mtimes = [self.path.stat().st_mtime] if self.path and self.path.is_file() else []
        try:
            acc_p = _accounts_file()
            if acc_p.is_file():
                mtimes.append(acc_p.stat().st_mtime)
        except OSError:
            pass
        self._mtime = max(mtimes) if mtimes else 0.0

    def _refresh_or_grace(self) -> None:
        """请求服务路径调用：提前刷新窗口内遇瞬态故障时，若旧 accessToken 仍未真过期则宽限放行。"""
        try:
            self._refresh()
        except Exception as exc:
            s = self._session()
            auth = s.get("auth") or {}
            if not getattr(exc, "_fatal_auth_rejection", False) and _auth_still_valid_now(auth):
                _log(f"⚠️ 提前刷新失败但旧 token 尚未真实过期，本轮暂沿用旧凭据：{exc}", level="warning")
                return
            raise

    def _refresh(self):
        """调后端刷新 token，写回 auth 文件与缓存。"""
        s = self._session()
        auth = s.get("auth") or {}
        headers = self._build_headers_from(auth, s.get("account") or {})
        headers["X-Refresh-Token"] = auth.get("refreshToken", "")
        headers["X-Auth-Refresh-Source"] = "plugin"
        url = f"{_backend_for_auth(auth)}/v2/plugin/auth/token/refresh"
        try:
            with httpx.Client(timeout=15) as c:
                r = c.post(url, headers=headers, json={})
        except Exception as e:
            raise RuntimeError(f"刷新 token 网络失败：{e}")
        try:
            data = r.json()
        except ValueError:
            # 网关/边缘层直接回 HTML 页不是「网络失败」：分开报，否则运维会去查网络而不是查账号
            data = r.text or ""
        if not isinstance(data, dict) or data.get("code") != 0 or not data.get("data"):
            kind = _refresh_dead_kind(data)
            detail = _refresh_failure_detail(r.status_code, data)
            if _is_definitive_refresh_dead(r.status_code, data):
                target_uid = str((s.get("account") or {}).get("uid") or "")
                _set_account_invalid_reason(target_uid, detail)
                self._cached = None
            err = RuntimeError(f"刷新 token 失败（{detail}）")
            is_fatal = (
                r.status_code in (400, 401, 403)
                or kind in ("revoked", "expired", "invalid_grant", "12153")
            )
            if is_fatal:
                setattr(err, "_fatal_auth_rejection", True)
            raise err
        new_auth = dict(data["data"])
        new_auth.pop("invalidReason", None)
        # 继承部分字段
        new_auth["domain"] = new_auth.get("domain") or auth.get("domain")
        new_auth["lastRefreshTime"] = int(time.time() * 1000)
        # 计算 expiresAt（若后端没直接给）
        if not new_auth.get("expiresAt") and new_auth.get("expiresIn"):
            new_auth["expiresAt"] = int(time.time() * 1000) + new_auth["expiresIn"] * 1000
        if not new_auth.get("refreshExpiresAt") and new_auth.get("refreshExpiresIn"):
            new_auth["refreshExpiresAt"] = int(time.time() * 1000) + new_auth["refreshExpiresIn"] * 1000
        self._save_tokens(s, new_auth)

    def _build_headers_from(self, auth: dict, account: dict) -> dict:
        intl = _backend_for_auth(auth) == BACKEND_INTL
        domain = auth.get("domain") or (INTL_DOMAIN if intl else DEFAULT_DOMAIN)
        h = {
            "Content-Type": "application/json",
            "Accept": "application/json",
            "Authorization": f"Bearer {auth.get('accessToken','')}",
            "X-User-Id": account.get("uid", ""),
            "X-Domain": domain,
            "User-Agent": _get_user_agent(domain),
        }
        if intl:
            # 国际版个人号没有企业 ID：官方客户端形态是显式声明 X-No-Enterprise-Id: 1，
            # 而不是发一个空的 X-Enterprise-Id（空值属可疑指纹）；Origin/Referer 需与
            # X-Domain 同域。国内版分支保持原样（零回归）。
            h["X-No-Enterprise-Id"] = "1"
            h["Origin"] = BACKEND_INTL
            h["Referer"] = f"{BACKEND_INTL}/"
        else:
            h["X-Enterprise-Id"] = account.get("enterpriseId", "")
            h["X-Tenant-Id"] = account.get("enterpriseId", "")
        # 设备风控头：桌面端所有敏感请求均携带（Turing Shield SDK 生成）。
        # 取不到时优雅降级为不带该头（借鉴 xiaofan6ya/workbuddy2api，MIT）。
        tok = _get_turing_device_token()
        if tok:
            h["X-Device-Token"] = tok
        return h

    def get_headers(self) -> dict:
        """返回带最新 token 的后端请求 header；必要时先刷新。"""
        if self._is_expired():
            with self._lock:
                if self._is_expired():
                    self._refresh_or_grace()
        with self._lock:
            s = self._session()
        # 建头移出锁：turing fork 不再阻塞其他线程的请求
        return self._build_headers_from(s.get("auth") or {}, s.get("account") or {})

    def get_active_uid(self) -> str:
        s = self._session()
        account = s.get("account") or {}
        return str(account.get("uid") or "")

    def list_all_accounts(self) -> list[tuple[str, dict]]:
        active_uid, accounts = _read_all_accounts()
        if not accounts and self.path and not _accounts_file_is_managed():
            s = self._session()
            uid = (s.get("account") or {}).get("uid") or "default"
            return [(str(uid), s)]
        return list(accounts.items())

    def get_headers_for_uid(self, uid: str) -> dict:
        # 全程无锁读文件 + 锁外调 get_headers：消除锁内重入 self._lock 的自死锁
        active_uid, accounts = _read_all_accounts()
        if not accounts:
            return self.get_headers()
        session = accounts.get(uid)
        if not session or not isinstance(session, dict):
            return self.get_headers()
        auth = session.get("auth") or {}
        account = session.get("account") or {}
        if not _auth_is_expired(auth):
            return self._build_headers_from(auth, account)
        with self._lock:
            _, accounts = _read_all_accounts()
            session = accounts.get(uid, session)
            auth = session.get("auth") or {}
            account = session.get("account") or {}
            # 保持原语义：缺 expiresAt 的会话不触发刷新（legacy 长效 token）
            expires_at = auth.get("expiresAt") or 0
            if expires_at and _auth_is_expired(auth):
                self._refresh_session_tokens(uid, session)
                _, accounts = _read_all_accounts()
                session = accounts.get(uid, session)
                auth = session.get("auth") or {}
                account = session.get("account") or {}
        return self._build_headers_from(auth, account)

    def switch_active_account(self, uid: str) -> bool:
        with self._lock:
            ok = _set_active_account(uid)
            if ok:
                try:
                    self._cached = self._read_raw()
                    acc_path = _accounts_file()
                    if acc_path.is_file():
                        self._mtime = acc_path.stat().st_mtime
                except Exception:
                    pass
            return ok

    def _refresh_session_tokens(self, uid: str, session: dict, *, force: bool = False):
        uid_lock = self._get_uid_refresh_lock(uid)
        with uid_lock:
            # 获得锁后二次检查：可能上一并发请求已完成刷新并落盘，避免重复网络调用
            old_auth = (session.get("auth") or {}) if isinstance(session, dict) else {}
            old_lr = old_auth.get("lastRefreshTime")
            _, accounts = _read_all_accounts(force=True)
            fresh_session = accounts.get(uid, session)
            fresh_auth = (fresh_session.get("auth") or {}) if isinstance(fresh_session, dict) else {}
            if fresh_auth and not _auth_is_expired(fresh_auth):
                if not force or (fresh_auth.get("lastRefreshTime") and fresh_auth.get("lastRefreshTime") != old_lr):
                    return

            auth = fresh_auth or session.get("auth") or {}
            account = (fresh_session.get("account") or session.get("account") or {}) if isinstance(fresh_session, dict) else (session.get("account") or {})
            refresh_token = auth.get("refreshToken", "")
            if not refresh_token:
                return
            headers = self._build_headers_from(auth, account)
            headers["X-Refresh-Token"] = refresh_token
            headers["X-Auth-Refresh-Source"] = "plugin"
            url = f"{_backend_for_auth(auth)}/v2/plugin/auth/token/refresh"
            try:
                with httpx.Client(timeout=15) as c:
                    r = c.post(url, headers=headers, json={})
            except Exception as e:
                _log(f"刷新账号 {uid[:8]}... 异常: {e}")
                return
            try:
                data = r.json()
            except ValueError:
                # 网关/边缘层直接回 HTML 页不是「异常」：与 _refresh 同口径带死法标签，便于分辨吊销与拦截
                data = r.text or ""
            if not isinstance(data, dict) or data.get("code") != 0 or not data.get("data"):
                detail = _refresh_failure_detail(r.status_code, data)
                _log(f"刷新账号 {uid[:8]}... 响应异常（{detail}）")
                if _is_definitive_refresh_dead(r.status_code, data):
                    _set_account_invalid_reason(uid, detail)
                    self._cached = None
                return
            new_auth = dict(data["data"])
            new_auth.pop("invalidReason", None)
            new_auth["domain"] = new_auth.get("domain") or auth.get("domain")
            new_auth["lastRefreshTime"] = int(time.time() * 1000)
            if not new_auth.get("expiresAt") and new_auth.get("expiresIn"):
                new_auth["expiresAt"] = int(time.time() * 1000) + new_auth["expiresIn"] * 1000
            if not new_auth.get("refreshExpiresAt") and new_auth.get("refreshExpiresIn"):
                new_auth["refreshExpiresAt"] = int(time.time() * 1000) + new_auth["refreshExpiresIn"] * 1000

            with _ACCOUNTS_FILE_LOCK:
                acc_path = _accounts_file()
                if acc_path.is_file():
                    try:
                        cfg = json.loads(acc_path.read_text(encoding="utf-8-sig"))
                        if uid in cfg.get("accounts", {}):
                            cfg["accounts"][uid]["auth"] = new_auth
                            _atomic_write_json(acc_path, cfg)
                            _read_all_accounts(force=True)
                    except Exception as e:
                        _log(f"写回刷新 token 失败: {e}")

    def summary(self) -> dict:
        s = self._session()
        auth = s.get("auth") or {}
        acct = s.get("account") or {}
        exp = auth.get("expiresAt", 0)
        return {
            "uid": acct.get("uid"),
            "nickname": acct.get("nickname"),
            "enterpriseName": acct.get("enterpriseName"),
            "token_expires_at": exp,
            "token_expired": self._is_expired(),
        }


def _recover_session_on_401(cred, uid: str, rid: str = "") -> dict | None:
    """上游返回 HTTP 401 时尝试强制刷新一次对应账号凭据；成功返回新请求头，失败则落盘吊销状态。"""
    if not cred:
        return None
    target_uid = uid or ""
    if not target_uid and hasattr(cred, "get_active_uid"):
        try:
            target_uid = cred.get_active_uid() or ""
        except Exception:
            target_uid = ""
    refresh_fn = getattr(cred, "_refresh", None)
    if not callable(refresh_fn):
        return None

    session = None
    if target_uid and hasattr(cred, "list_all_accounts"):
        try:
            for u, sess in cred.list_all_accounts():
                if u == target_uid and isinstance(sess, dict):
                    session = sess
                    break
        except Exception:
            session = None
    if session is None and hasattr(cred, "peek_active_session"):
        try:
            session = cred.peek_active_session()
        except Exception:
            session = None
    if not isinstance(session, dict):
        return None
    auth = session.get("auth") or {}
    if not (isinstance(auth, dict) and str(auth.get("refreshToken") or "").strip()):
        return None

    prefix = f"[{rid}] " if rid else ""
    active_uid = getattr(cred, "get_active_uid", lambda: "")()
    if target_uid and active_uid and target_uid != active_uid and hasattr(cred, "_refresh_session_tokens"):
        try:
            cred._refresh_session_tokens(target_uid, session, force=True)
            _, accounts = _read_all_accounts(force=True)
            fresh = accounts.get(target_uid) or {}
            fresh_auth = fresh.get("auth") or {}
            if fresh_auth.get("invalidReason"):
                _log(f"{prefix}⚠️ 账号 {target_uid[:8]}... 授权已失效或被吊销，请重新网页授权登录")
                return None
            if fresh_auth.get("lastRefreshTime") != auth.get("lastRefreshTime") or not _auth_is_expired(fresh_auth):
                if hasattr(cred, "get_headers_for_uid"):
                    _log(f"{prefix}♻️ 账号 {target_uid[:8]}... 遇 HTTP 401 自动刷新凭据成功，重试请求")
                    return cred.get_headers_for_uid(target_uid)
        except Exception as exc:
            _log(f"{prefix}⚠️ 账号 {target_uid[:8]}... 401 后刷新失败: {exc}")
        return None

    lock = getattr(cred, "_lock", None)
    try:
        with (lock if lock is not None else nullcontext()):
            refresh_fn()
        _log(f"{prefix}♻️ 账号 {target_uid[:8] if target_uid else 'active'}... 遇 HTTP 401 自动刷新凭据成功，重试请求")
        if target_uid and hasattr(cred, "get_headers_for_uid"):
            return cred.get_headers_for_uid(target_uid)
        return cred.get_headers()
    except Exception as exc:
        _log(f"{prefix}⚠️ 账号 {target_uid[:8] if target_uid else 'active'}... 401 后刷新失败（需重新授权登录）: {exc}")
        return None


async def _async_recover_session_on_401(cred_or_rotator, uid: str, rid: str = "") -> dict | None:
    mgr = getattr(cred_or_rotator, "cred_mgr", None) or cred_or_rotator or CONFIG.get("cred")
    return await asyncio.to_thread(_recover_session_on_401, mgr, uid, rid)


# ---------------------------------------------------------------------------
# 模型列表与配置
# ---------------------------------------------------------------------------

def _model_settings_file() -> str:
    # %LOCALAPPDATA% 优先，缺省时从用户主目录派生。优先 workbuddy2api，若无且 codebuddy2openai 存在则回退
    base = os.environ.get("LOCALAPPDATA", str(Path.home() / "AppData" / "Local"))
    wb_file = os.path.join(base, "workbuddy2api", "model_settings.json")
    if os.path.exists(wb_file):
        return wb_file
    cb_file = os.path.join(base, "codebuddy2openai", "model_settings.json")
    if os.path.exists(cb_file):
        return cb_file
    d = os.path.join(base, "workbuddy2api")
    os.makedirs(d, exist_ok=True)
    return wb_file


_model_settings_cache: dict = {}
_model_settings_sig: tuple[float, int] = (0.0, 0)


def _load_model_settings(force: bool = False) -> dict:
    global _model_settings_sig, _model_settings_cache
    p = Path(_model_settings_file())
    try:
        st = p.stat()
    except OSError:
        _model_settings_sig = (0.0, 0)
        _model_settings_cache = {}
        return {}
    sig = (st.st_mtime, st.st_size)
    if not force and sig == _model_settings_sig and _model_settings_cache:
        return _model_settings_cache
    try:
        data = json.loads(p.read_text(encoding="utf-8-sig"))
        if isinstance(data, dict):
            _model_settings_cache = data
            _model_settings_sig = sig
    except Exception:
        pass
    return _model_settings_cache


# ---------------------------------------------------------------------------
# 模型可用性感知（运行时学习 + 预标记 + 清单模式）
# ---------------------------------------------------------------------------

_availability_cache: dict = {}
_availability_sig: tuple[float, int] = (0.0, 0)
_AVAILABILITY_LOCK = threading.Lock()


def _availability_file() -> str:
    """model_availability.json 路径（%LOCALAPPDATA%/workbuddy2api/，与 accounts.json 同目录）。"""
    base = os.environ.get("LOCALAPPDATA", str(Path.home() / "AppData" / "Local"))
    return str(Path(base) / "workbuddy2api" / "model_availability.json")


def _load_availability(force: bool = False) -> dict:
    """按 mtime+size 签名缓存读 model_availability.json，损坏/缺失降级为空映射。"""
    global _availability_sig, _availability_cache
    p = Path(_availability_file())
    try:
        st = p.stat()
    except OSError:
        _availability_sig = (0.0, 0)
        _availability_cache = {}
        return {}
    sig = (st.st_mtime, st.st_size)
    if not force and sig == _availability_sig:
        return _availability_cache
    try:
        data = json.loads(p.read_text(encoding="utf-8-sig"))
        if isinstance(data, dict):
            _availability_cache = data
            _availability_sig = sig
        else:
            _availability_cache = {}
    except Exception as e:
        _log(f"读取 model_availability.json 失败，按空映射处理：{e}", level="debug")
        _availability_cache = {}
    return _availability_cache


def _save_availability(data: dict) -> None:
    """原子写回 model_availability.json（先写临时文件再替换）。"""
    p = Path(_availability_file())
    p.parent.mkdir(parents=True, exist_ok=True)
    tmp = p.with_suffix(".json.tmp")
    tmp.write_text(json.dumps(data, ensure_ascii=False, indent=2), encoding="utf-8")
    os.replace(str(tmp), str(p))
    global _availability_sig
    _availability_sig = (p.stat().st_mtime, p.stat().st_size)


def _update_availability_entry(model: str, source: str, uid: str | None = None) -> None:
    """写入一条可用性证据（per-uid，源 runtime-200 / runtime-11102），幂等更新 lastSeenMs。

    读写均走 mtime+size 签名缓存（本文件唯一写者是 converter 自身，签名命中即内存真源）：
    - 写盘节流：源未变化且 lastSeenMs 距上次 < 5 分钟时只更新内存，不落盘——
      高频成功请求（Agent 长会话）不必每次全量写 JSON；状态翻转立即落盘。
    - 内存连续：同窗口内重复标记时 lastSeenMs 在内存中连续推进，不会被磁盘旧值回灌。
    """
    global _availability_cache
    uid = str(uid or "").strip() or "default"
    now_ms = int(time.time() * 1000)
    with _AVAILABILITY_LOCK:
        data = json.loads(json.dumps(_load_availability()))
        accounts = data.get("accounts")
        if not isinstance(accounts, dict):
            accounts = {}
            data["accounts"] = accounts
        entry = accounts.get(uid)
        if not isinstance(entry, dict):
            entry = {}
            accounts[uid] = entry
        prev = entry.get(model)
        # 同状态节流：5 分钟内重复同一 source 只刷内存 lastSeenMs
        if (
            isinstance(prev, dict)
            and prev.get("source") == source
            and (now_ms - prev.get("lastSeenMs", 0)) < 300_000
        ):
            prev["lastSeenMs"] = now_ms
            _availability_cache = data
            return
        entry[model] = {
            "source": source,
            "firstSeenMs": prev["firstSeenMs"] if isinstance(prev, dict) and prev.get("firstSeenMs") else now_ms,
            "lastSeenMs": now_ms,
        }
        _availability_cache = data
        _save_availability(data)


def _mark_model_unavailable(model: str, uid: str | None = None) -> None:
    """运行时学习：上游 11102 未授权 → 记该模型（该账号）不可用。"""
    _update_availability_entry(model, "runtime-11102", uid=uid)


def _mark_model_available(model: str, uid: str | None = None) -> None:
    """运行时学习：成功调用 → 覆盖不可用记录（账号升级套餐后模型回归可用）。"""
    _update_availability_entry(model, "runtime-200", uid=uid)


def _premarked_unavailable() -> set[str]:
    """预标记：GPT_FALLBACK_MAP 的键即「需海外套餐授权」模型（静态兜底，不踩雷先标记）。"""
    return set(GPT_FALLBACK_MAP.keys())


def _effective_unavailable(uid: str | None = None) -> set[str]:
    """有效不可用集合 = 预标记兜底 + per-uid 运行时证据（runtime-200 可覆盖预标记）。"""
    uid = str(uid or "").strip() or "default"
    data = _load_availability()
    accounts = data.get("accounts")
    entry = accounts.get(uid) if isinstance(accounts, dict) else None
    if not isinstance(entry, dict):
        return _premarked_unavailable()
    unavailable = set(_premarked_unavailable())
    for model, rec in entry.items():
        if not isinstance(rec, dict):
            continue
        src = rec.get("source")
        if src == "runtime-11102":
            unavailable.add(model)
        elif src == "runtime-200":
            unavailable.discard(model)
    return unavailable


def _normalize_list_mode(value) -> str:
    """清单模式归一：非法/缺失 → 'all'（全量标记，向后兼容旧设置）。"""
    return str(value or "").strip().lower() if str(value or "").strip().lower() in ("all", "available") else "all"


def _active_uid() -> str:
    """当前活跃账号 uid（accounts.json 的 active_uid），读取失败返回空串。"""
    acc_path = _accounts_file()
    if not acc_path.is_file():
        return ""
    try:
        cfg = json.loads(acc_path.read_text(encoding="utf-8-sig"))
        return str(cfg.get("active_uid") or "").strip()
    except Exception:
        return ""


MODEL_MAP = {
    "hy4": "hy4-preview",
    "hy4-preview": "hy4-preview",
    "hy4-preview-agent": "hy4-preview",
    "hunyuan-4": "hy4-preview",
    "hy3": "hy3-x",
    "hy3-preview": "hy3-x",
    "hy3-preview-agent": "hy3-x",
    "kimi-k3": "kimi-k3-1",
    "minimax-m3": "minimax-m3",
    # 常用 OpenAI / Codex 别名映射
    "gpt-4o": "gpt-5.6-luna",
    "gpt-4o-mini": "fast-model",
    "gpt-4": "deepseek-v4-pro",
    "gpt-4-turbo": "deepseek-v4-pro",
    "chatgpt-4o-latest": "gpt-5.6-sol",
    "o1": "deepseek-v4-pro",
    "o3-mini": "deepseek-v4-pro",
}

# 未授权海外 GPT 模型（11102）平滑降级映射
GPT_FALLBACK_MAP = {
    "gpt-6-astra": "deepseek-v4-pro",
    "gpt-5.6-sol": "deepseek-v4-pro",
    "gpt-5.6-terra": "glm-5.3",
    "gpt-5.6-luna": "fast-model",
    "gpt-5.5": "deepseek-v4-pro",
    "gpt-5.4": "deepseek-v4-pro",
    "gpt-5.3-codex": "deepseek-v4-pro",
}

DEFAULT_MODELS = [
    "auto",
    "gpt-6-astra",
    "gpt-5.6-sol",
    "gpt-5.6-terra",
    "gpt-5.6-luna",
    "gpt-5.5",
    "gpt-5.4",
    "gpt-5.3-codex",
    "gemini-3.5-flash",
    "hy4-preview",
    "hy4-preview-x",
    "hy3",
    "hy3-x",
    "glm-5.3",
    "glm-5.3-flash",
    "glm-5.2",
    "glm-5.1",
    "glm-5.0",
    "glm-5v-turbo",
    "glm-4.7",
    "glm-4.6",
    "glm-4.6v",
    "minimax-m3",
    "minimax-m2.5",
    "kimi-k3-1",
    "kimi-k3",
    "kimi-k2.7",
    "kimi-k2.6",
    "kimi-k2.5",
    "kimi-k2-thinking",
    "deepseek-v4.1-flash",
    "deepseek-v4-pro",
    "deepseek-v4-flash",
    "deepseek-v3-2-volc",
    "hunyuan-2.0-thinking",
    "hunyuan-chat",
    "fast-model",
    "default",
]

_WORKBUDDY_MODELS_URL = "https://www.codebuddy.ai/v3/config"
_MODELS_TRANSPORT_OVERRIDE = None
_MODELS_CACHE: dict[str, dict] = {}  # uid -> {"models": list[str], "expires_at": float}
_MODELS_WINDOWS: dict[str, int] = {}  # model_id -> 上游窗口（maxInputTokens/maxAllowedSize）


def _merge_model_ids(static_models: list[str], dynamic_models: list[str] | None = None, custom_models: list[str] | None = None) -> list[str]:
    """合并静态基础模型、动态云端模型与用户自定义配置模型，去重并保持顺序。"""
    seen = set()
    result = []
    for m in static_models or []:
        if m and m not in seen:
            seen.add(m)
            result.append(m)
    for m in dynamic_models or []:
        if m and m not in seen:
            seen.add(m)
            result.append(m)
    for m in custom_models or []:
        if m and m not in seen:
            seen.add(m)
            result.append(m)
    return result


def _reported_context_length(model_id: str, settings: dict, windows: dict):
    """解析上报给客户端的上下文窗口（/v1/models 条目顶层 context_length）。

    统一取最高可用上下文（由 _fetch_remote_models 采集）。
    上下文修改功能已移除，始终只保留最高可用上下文（不受手改配置覆盖）。
    无有效值时返回 None，响应不携带该字段（客户端自行回退）。
    """
    w = windows.get(model_id)
    if isinstance(w, int) and not isinstance(w, bool) and w > 0:
        return w
    return None


def _call_failover(rotator, uid, model_name, status_code, err_payload, attempt=None):
    """安全调用 rotator.record_failure_and_failover，兼容历史未接收 attempt 关键字参数的 mock 对象。"""
    if not rotator:
        return None
    try:
        return rotator.record_failure_and_failover(uid, model_name, status_code, err_payload, attempt=attempt)
    except TypeError:
        return rotator.record_failure_and_failover(uid, model_name, status_code, err_payload)




async def _fetch_remote_models(*, transport=None) -> list[str]:
    """尝试从云端获取动态模型列表，按 UID 隔离缓存，失败时优雅降级返回缓存或空列表，并在 debug 级别输出可观测诊断日志。"""
    global _MODELS_CACHE
    now = time.time()

    token = ""
    uid = ""
    auth: dict = {}
    cred = CONFIG.get("cred")
    if cred is not None:
        try:
            session = cred.get_active_session()
            auth = session.get("auth") or {}
            account = session.get("account") or {}
            token = auth.get("accessToken") or ""
            uid = account.get("uid") or ""
        except Exception as e:
            _log(f"动态模型凭据读取降级 (CredentialManager): {_sanitize_log_text(str(e))}", level="debug")
    if not token:
        try:
            path = _accounts_file()
            if path.is_file():
                cfg = json.loads(path.read_text(encoding="utf-8-sig"))
                uid, session = _load_active_session(cfg)
                auth = session.get("auth") or {}
                token = auth.get("accessToken") or ""
        except Exception as e:
            _log(f"动态模型凭据读取降级 (accounts.json): {_sanitize_log_text(str(e))}", level="debug")

    cache_key = str(uid).strip() or "default"
    cached = _MODELS_CACHE.get(cache_key, {})
    cached_models = cached.get("models") or []
    if cached_models and now < cached.get("expires_at", 0.0):
        return list(cached_models)

    use_transport = transport or _MODELS_TRANSPORT_OVERRIDE
    if not token and use_transport is None:
        _log("动态模型拉取降级: 未获取到可用登录凭据或Token", level="debug")
        return list(cached_models)

    headers = {
        "Authorization": f"Bearer {token}" if token else "",
        "X-User-Id": str(uid),
        "User-Agent": _get_user_agent(auth.get("domain")),
    }
    endpoints = [
        # 国内站取 30 个模型、国际站 18 个；主机必须按活跃账号区域选（国际版 token 打国内站 401）
        ("CodeBuddy", f"{_backend_for_auth(auth)}/v2/enterprises/personal/models"),
        ("WorkBuddy", _WORKBUDDY_MODELS_URL),
    ]

    async def _fetch_source(client: httpx.AsyncClient, label: str, url: str) -> tuple[list[str], dict[str, int]]:
        req_headers = dict(headers)
        if "codebuddy.ai" in url or "workbuddy" in label.lower():
            req_headers["User-Agent"] = "WorkBuddy/2.0.0"
        try:
            r = await client.get(url, headers=req_headers)
            if r.status_code == 200:
                try:
                    body = r.json()
                except Exception as e:
                    _log(f"动态模型拉取降级 [{label}]: 响应JSON解析失败 ({_sanitize_log_text(str(e))})", level="debug")
                    return [], {}

                if isinstance(body, dict) and body.get("code") == 0 and isinstance(body.get("data"), dict):
                    raw_models = body["data"].get("models")
                    if isinstance(raw_models, list):
                        m_list = []
                        w_map = {}
                        for m in raw_models:
                            if isinstance(m, dict):
                                mid = m.get("id")
                                if mid and mid != "hunyuan-image-v3.0":
                                    m_list.append(str(mid))
                                    # 提取最高可用上下文窗口：
                                    # 收集 contextWindow.supportedLengths、maxLength、defaultLength、
                                    # maxInputTokens、maxAllowedSize 中的所有候选值取最大值，
                                    # 确保客户端能完整使用模型实际支持的最高可用上下文（如 1M），规避 300k 截断过早触发压缩。
                                    candidates = []
                                    cw = m.get("contextWindow")
                                    if isinstance(cw, dict):
                                        sl = cw.get("supportedLengths")
                                        if isinstance(sl, list):
                                            for l_item in sl:
                                                if isinstance(l_item, int) and not isinstance(l_item, bool) and l_item > 0:
                                                    candidates.append(l_item)
                                        for k in ("maxLength", "defaultLength"):
                                            v = cw.get(k)
                                            if isinstance(v, int) and not isinstance(v, bool) and v > 0:
                                                candidates.append(v)
                                    for k in ("maxInputTokens", "maxAllowedSize"):
                                        v = m.get(k)
                                        if isinstance(v, int) and not isinstance(v, bool) and v > 0:
                                            candidates.append(v)
                                    if candidates:
                                        w_map[str(mid)] = max(candidates)
                        return m_list, w_map
                    else:
                        _log(f"动态模型拉取降级 [{label}]: models字段缺失或非列表 (type={type(raw_models).__name__})", level="debug")
                else:
                    err_code = body.get("code") if isinstance(body, dict) else "unknown"
                    _log(f"动态模型拉取降级 [{label}]: 响应结构异常或业务状态码错误 (code={err_code})", level="debug")
            else:
                _log(f"动态模型拉取降级 [{label}]: HTTP {r.status_code}", level="debug")
        except httpx.TimeoutException as e:
            _log(f"动态模型拉取降级 [{label}]: 请求超时 ({_sanitize_log_text(str(e))})", level="debug")
        except httpx.HTTPError as e:
            _log(f"动态模型拉取降级 [{label}]: 网络/HTTP异常 ({_sanitize_log_text(str(e))})", level="debug")
        except json.JSONDecodeError as e:
            _log(f"动态模型拉取降级 [{label}]: 响应JSON解析失败 ({_sanitize_log_text(str(e))})", level="debug")
        except Exception as e:
            _log(f"动态模型拉取降级 [{label}]: 未知异常 ({_sanitize_log_text(str(e))})", level="debug")
        return [], {}

    try:
        client_kwargs = {"timeout": 10}
        if use_transport is not None:
            client_kwargs["transport"] = use_transport
        async with httpx.AsyncClient(**client_kwargs) as c:
            results = await asyncio.gather(
                *(_fetch_source(c, label, url) for label, url in endpoints),
                return_exceptions=True
            )

        combined_models: list[str] = []
        source_window_maps: list[dict] = []
        seen = set()

        for res in results:
            if isinstance(res, tuple) and len(res) == 2:
                m_list, w_map = res
                for mid in m_list:
                    if mid not in seen:
                        seen.add(mid)
                        combined_models.append(mid)
                source_window_maps.append(w_map)

        combined_windows = _merge_windows_by_priority(source_window_maps)

        if combined_models:
            if combined_windows:
                _MODELS_WINDOWS.update(combined_windows)
            _MODELS_CACHE[cache_key] = {"models": combined_models, "expires_at": now + 60.0}
            return list(combined_models)
        else:
            _log("动态模型拉取降级: 双端返回有效模型列表均为空", level="debug")
    except Exception as e:
        _log(f"动态模型拉取降级: 未知异常 ({_sanitize_log_text(str(e))})", level="debug")

    return list((_MODELS_CACHE.get(cache_key) or {}).get("models") or [])


def _merge_windows_by_priority(maps: list[dict]) -> dict[str, int]:
    """合并多个上游源的模型窗口映射，取两源中的最高可用窗口。"""
    merged_val: dict[str, int] = {}
    for w_map in maps:
        if not isinstance(w_map, dict):
            continue
        for mid, item in w_map.items():
            if isinstance(item, tuple) and len(item) == 2:
                val = item[0]
            elif isinstance(item, int) and not isinstance(item, bool):
                val = item
            else:
                continue
            if isinstance(val, int) and val > 0:
                merged_val[mid] = max(merged_val.get(mid, 0), val)
    return merged_val


def _resolve_windows_with_fallback(remote_map: dict[str, int], static_map: dict[str, int]) -> dict[str, int]:
    """远程权威优先与静态目录安全回退（ChatGPT 对拍 P1-1 落地）。

    - 远程有效时以远程为权威（authoritative），禁止静态历史旧数据通过无脑 max() 抬高真实降级；
    - 远程缺失/异常时，安全回退到静态 catalog 兜底。
    """
    result: dict[str, int] = {}
    # 先填入静态 fallback
    if isinstance(static_map, dict):
        for k, v in static_map.items():
            if isinstance(v, int) and not isinstance(v, bool) and v > 0:
                result[k] = v
    # 远程权威覆盖（若远程存在有效值，直接作为权威结果）
    if isinstance(remote_map, dict):
        for k, v in remote_map.items():
            if isinstance(v, int) and not isinstance(v, bool) and v > 0:
                result[k] = v
    return result

_BLOCKED_IMAGE_HOSTS = {
    "localhost", "localhost.localdomain", "ip6-localhost", "ip6-loopback",
    "metadata", "metadata.google.internal", "metadata.azure.internal",
}
_CGNAT_NETWORK = ipaddress.ip_network("100.64.0.0/10")


def _ip_is_public(ip: ipaddress.IPv4Address | ipaddress.IPv6Address) -> bool:
    """判定 IP 是否为可安全访问的公网地址（拒绝回环/私网/链路本地/保留段/CGNAT）。"""
    return not (
        ip.is_private
        or ip.is_loopback
        or ip.is_link_local
        or ip.is_multicast
        or ip.is_reserved
        or ip.is_unspecified
        # IPv4 共享地址段 (RFC 6598 100.64.0.0/10) 在 Python 3.11/3.12 的 is_private 与 is_link_local 均为 False
        or (isinstance(ip, ipaddress.IPv4Address) and ip in _CGNAT_NETWORK)
        or (isinstance(ip, ipaddress.IPv6Address) and ip.ipv4_mapped is not None
            and not _ip_is_public(ip.ipv4_mapped))
    )


def _resolve_host_ips(host: str) -> list:
    """解析主机名为 IP 列表（含 IPv4/IPv6）。解析失败返回空列表。"""
    import socket as _socket
    try:
        infos = _socket.getaddrinfo(host, None)
    except Exception:
        return []
    ips = []
    for info in infos:
        try:
            ips.append(ipaddress.ip_address(info[4][0]))
        except Exception:
            continue
    return ips


def _resolve_public_connect_ip(host: str) -> tuple[Optional[str], str]:
    """把主机解析为「可直接连接的公网 IP」；拒绝时返回 (None, 原因)。

    这是 SSRF 主机/IP 判定的**唯一实现**：URL 级校验 `_url_is_safe_for_fetch`
    与实际下载路径 `_url_to_data_uri`（逐跳）都经由它，杜绝两处逻辑漂移
    —— 历史教训是「一处被改、另一处才是真正生效的防线」，改动者据此产生虚假信心。

    规则：
      - 命中本机/云元数据主机名单（含 `*.localhost` 后缀）直接拒绝；
      - 纯 IP 字面量：无需 DNS，直接判定；
      - 域名：要求**每一个**解析结果都是公网地址（防「一公网一内网」混合解析），
        并返回首个公网 IP 供调用方**绑定连接**，从而消除「校验一次、连接时再解析
        一次」的 DNS rebinding 窗口。
    """
    host = (host or "").strip().lower()
    if not host:
        return None, "缺少主机名"
    if host in _BLOCKED_IMAGE_HOSTS or host.endswith(".localhost"):
        return None, f"禁止访问本机/元数据主机: {host}"

    # 纯 IP 直连：直接判定，无需 DNS
    try:
        literal = ipaddress.ip_address(host)
    except ValueError:
        literal = None
    if literal is not None:
        if not _ip_is_public(literal):
            return None, f"禁止访问内网/保留地址: {literal}"
        return str(literal), ""

    ips = _resolve_host_ips(host)
    if not ips:
        return None, f"域名无法解析: {host}"
    for ip in ips:
        if not _ip_is_public(ip):
            return None, f"域名 {host} 解析到内网/保留地址: {ip}"
    return str(ips[0]), ""


def _url_is_safe_for_fetch(url: str) -> tuple[bool, str]:
    """SSRF 前置校验（URL 级）：仅允许 http(s)，禁止内网/回环/元数据地址。

    返回 (是否安全, 拒绝原因)。主机/IP 判定全部委托给 `_resolve_public_connect_ip`
    —— 与实际下载路径同源，不存在第二份实现。
    """
    from urllib.parse import urlsplit
    try:
        parts = urlsplit(url)
    except Exception as e:
        return False, f"URL 解析失败: {e}"

    if parts.scheme not in ("http", "https"):
        return False, f"不支持的协议: {parts.scheme}"

    _, reason = _resolve_public_connect_ip(parts.hostname or "")
    return (False, reason) if reason else (True, "")


_MAX_BMP_PIXELS = 40_000_000


def _png_chunk(tag: bytes, payload: bytes) -> bytes:
    return (
        struct.pack(">I", len(payload))
        + tag
        + payload
        + struct.pack(">I", zlib.crc32(tag + payload) & 0xFFFFFFFF)
    )


def _bmp_to_png(data: bytes) -> bytes:
    """纯标准库将 24/32-bit BMP（含 top-down/bottom-up DIB）无损编码为 PNG 字节。"""
    if len(data) < 54 or data[:2] != b"BM":
        raise ValueError("not a BMP image")
    offset = struct.unpack_from("<I", data, 10)[0]
    header_size = struct.unpack_from("<I", data, 14)[0]
    width = struct.unpack_from("<i", data, 18)[0]
    height = struct.unpack_from("<i", data, 22)[0]
    planes = struct.unpack_from("<H", data, 26)[0]
    bpp = struct.unpack_from("<H", data, 28)[0]
    compression = struct.unpack_from("<I", data, 30)[0] if header_size >= 40 else 0
    if planes != 1 or width <= 0 or height == 0 or compression not in (0, 3) or bpp not in (24, 32):
        raise ValueError("unsupported BMP variant")
    topdown = height < 0
    height = abs(height)
    if width * height > _MAX_BMP_PIXELS:
        raise ValueError("BMP dimensions exceed safety pixel limit")
    row_size = ((bpp * width + 31) // 32) * 4
    if offset + row_size * height > len(data):
        raise ValueError("truncated BMP payload")
    px_bytes = bpp // 8
    rows: list[bytes] = []
    alpha_used = False
    for y in range(height):
        src_y = y if topdown else height - 1 - y
        base = offset + src_y * row_size
        row = bytearray()
        for x in range(width):
            pos = base + x * px_bytes
            b, g, r = data[pos], data[pos + 1], data[pos + 2]
            if bpp == 32:
                a = data[pos + 3]
                alpha_used = alpha_used or bool(a)
                row.extend((r, g, b, a))
            else:
                row.extend((r, g, b))
        rows.append(bytes(row))
    has_alpha = bpp == 32
    if has_alpha and not alpha_used:
        rows = [bytes(v for i, v in enumerate(row) if i % 4 != 3) for row in rows]
        has_alpha = False
    raw = bytearray()
    for row in rows:
        raw.append(0)
        raw.extend(row)
    ihdr = struct.pack(">IIBBBBB", width, height, 8, 6 if has_alpha else 2, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + _png_chunk(b"IHDR", ihdr)
        + _png_chunk(b"IDAT", zlib.compress(bytes(raw), 9))
        + _png_chunk(b"IEND", b"")
    )


def _normalize_image_data_uri(uri: str) -> str:
    """将客户端直传的 data:image/bmp（或 BM 魔数图）转为兼容的 data:image/png;base64。"""
    if not isinstance(uri, str) or not uri.startswith("data:") or ";base64," not in uri:
        return uri
    meta, payload = uri.split(",", 1)
    mime = meta[5:].split(";", 1)[0].strip().lower()
    is_bmp_mime = mime in ("image/bmp", "image/x-ms-bmp", "image/x-bmp")
    if not is_bmp_mime and mime not in ("application/octet-stream", "image/png", "image/jpeg"):
        return uri
    try:
        raw = base64.b64decode(payload, validate=False)
    except Exception:
        return uri
    if not (is_bmp_mime or raw.startswith(b"BM")):
        return uri
    try:
        png_bytes = _bmp_to_png(raw)
        return "data:image/png;base64," + base64.b64encode(png_bytes).decode("ascii")
    except Exception as exc:
        _log(f"⚠️ BMP 图片转码 PNG 失败，保留原始 URI：{exc}", level="debug")
        return uri


async def _url_to_data_uri(url: str, timeout: float = 15.0) -> str:
    """下载远程图片并转为 data:image/...;base64,... URI（借鉴 neipor/codebuddy-cli2api）。

    安全约束（防 SSRF 与内存放大）：
      - 仅允许 http(s)，拒绝回环/私网/链路本地/元数据地址（含 redirect 逐跳校验）；
      - 单图默认 8MB 上限（WORKBUDDY2API_MAX_IMAGE_MB），超限即中止；
      - 必须返回 image/* 类型，否则拒绝内联。
    """
    if not url or url.startswith("data:"):
        return url
    if not url.startswith(("http://", "https://")):
        return url
    if MAX_IMAGE_BYTES <= 0:
        _log(f"⚠️ 远程图片下载已禁用 (WORKBUDDY2API_MAX_IMAGE_MB=0)，跳过: {url[:60]}", level="warning")
        return url

    low = url.lower().split("?", 1)[0]
    mime = "image/png"
    for ext, m in (
        (".png", "image/png"),
        (".jpg", "image/jpeg"),
        (".jpeg", "image/jpeg"),
        (".webp", "image/webp"),
        (".gif", "image/gif"),
        (".bmp", "image/bmp"),
    ):
        if low.endswith(ext):
            mime = m
            break

    try:
        # 逐跳手动跟随重定向，每一跳都重做 SSRF 校验（防「公网跳内网」）
        current = url
        for _ in range(5):
            from urllib.parse import urlsplit
            parts = urlsplit(current)
            orig_host = (parts.hostname or "").strip()
            port = parts.port or (443 if parts.scheme == "https" else 80)

            # 与 _url_is_safe_for_fetch 共用同一判定（含本机/元数据主机名单），
            # 并把连接绑定到已校验的 IP，杜绝「校验一次、连接时再解析一次」的
            # DNS rebinding 窗口。
            connect_ip, reason = _resolve_public_connect_ip(orig_host)
            if not connect_ip:
                _log(f"🚫 远程图片拒绝下载（{reason}）: {current[:60]}", level="warning")
                return url

            # 构造直连 URL 与连接扩展
            target_host = f"[{connect_ip}]" if ":" in connect_ip else connect_ip
            connect_url = parts._replace(netloc=f"{target_host}:{port}").geturl()

            host_hdr = f"{orig_host}:{port}" if parts.port else orig_host
            req_headers = {"User-Agent": USER_AGENT, "Host": host_hdr}
            req_extensions = {"sni_hostname": orig_host}

            async with httpx.AsyncClient(timeout=timeout, follow_redirects=False, trust_env=False) as c:
                async with c.stream("GET", connect_url, headers=req_headers, extensions=req_extensions) as r:
                    if r.status_code in (301, 302, 303, 307, 308):
                        loc = r.headers.get("location")
                        if not loc:
                            return url
                        from urllib.parse import urljoin
                        current = urljoin(current, loc)
                        continue
                    if r.status_code != 200:
                        _log(f"⚠️ 远程图片下载失败 HTTP {r.status_code}: {current[:60]}", level="warning")
                        return url

                    ct = r.headers.get("content-type", "").split(";")[0].strip().lower()
                    if ct.startswith("image/"):
                        mime = ct

                    # 依据 Content-Length 预判（快速拒绝明显超限的资源）
                    cl = r.headers.get("content-length")
                    if cl:
                        try:
                            if int(cl) > MAX_IMAGE_BYTES:
                                _log(
                                    f"🚫 远程图片超过 {MAX_IMAGE_MB:g}MB 上限 "
                                    f"(Content-Length={cl})，拒绝下载: {current[:60]}",
                                    level="warning",
                                )
                                return url
                        except ValueError:
                            pass

                    buf = bytearray()
                    async for chunk in r.aiter_bytes():
                        buf.extend(chunk)
                        if len(buf) > MAX_IMAGE_BYTES:
                            _log(
                                f"🚫 远程图片超过 {MAX_IMAGE_MB:g}MB 上限，已中止下载: {current[:60]}",
                                level="warning",
                            )
                            return url

                    raw_img = bytes(buf)
                    if not raw_img:
                        return url
                    if not ct.startswith("image/"):
                        _log(f"⚠️ 远程资源非图片类型 ({ct or 'unknown'})，拒绝内联: {current[:60]}", level="warning")
                        return url

                    if mime in ("image/bmp", "image/x-ms-bmp", "image/x-bmp") or raw_img.startswith(b"BM"):
                        try:
                            raw_img = _bmp_to_png(raw_img)
                            mime = "image/png"
                        except Exception as exc:
                            _log(f"⚠️ 远程 BMP 转码 PNG 失败 ({current[:60]}): {exc}", level="debug")
                    b64 = base64.b64encode(raw_img).decode("ascii")
                    return f"data:{mime};base64,{b64}"
    except Exception as e:
        _log(f"⚠️ 下载远程多模态图片失败 ({url[:60]}...): {e}", level="warning")
    return url


async def _inline_remote_images(messages: list) -> list:
    """遍历 messages 中的多模态部件，将远程 http(s) 图片自动下载转为 data-URI，并把 BMP data-URI 转为 PNG。"""
    if not isinstance(messages, list):
        return messages
    for msg in messages:
        if not isinstance(msg, dict):
            continue
        content = msg.get("content")
        if isinstance(content, list):
            for part in content:
                if isinstance(part, dict) and part.get("type") == "image_url":
                    iu = part.get("image_url")
                    if isinstance(iu, dict) and isinstance(iu.get("url"), str):
                        u = iu["url"]
                        if u.startswith(("http://", "https://")):
                            u = await _url_to_data_uri(u)
                        iu["url"] = _normalize_image_data_uri(u)
                    elif isinstance(iu, str):
                        u = await _url_to_data_uri(iu) if iu.startswith(("http://", "https://")) else iu
                        part["image_url"] = {"url": _normalize_image_data_uri(u)}
    return messages


# 后端请求体里出现过的额外字段（透传时若客户端给了就保留；max_completion_tokens 由入口收敛到 max_tokens）
PASSTHROUGH_BODY_KEYS = {
    "model", "messages", "tools", "tool_choice", "temperature",
    "max_tokens", "top_p", "stream",
    "stream_options", "stop", "presence_penalty", "frequency_penalty",
    "n", "response_format", "seed", "user", "reasoning_effort",
    "verbosity", "reasoning_summary", "chat_template_kwargs",
    "service_tier", "thinking",
}

# 工具 Schema 关键字类型纠偏（借鉴 niyouqianma/workbuddy2api-hub `140bbd52`）：
# 同一上游 copilot.tencent.com 的 Go 校验器对错误类型的 JSON Schema 关键字直接返回 400 / 11129；
# 只做纯类型纠偏与递归清理（不改写已合规的 Schema，不修改入参对象）。
_SCHEMA_NUMERIC_KEYS = (
    "minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum",
    "multipleOf", "minLength", "maxLength", "minItems", "maxItems",
    "minProperties", "maxProperties",
)
_SCHEMA_BOOLEAN_KEYS = ("uniqueItems", "deprecated", "readOnly", "writeOnly")
_SCHEMA_STRING_KEYS = ("description", "title", "format", "pattern")


def _coerce_schema_number(value: Any) -> int | float | None:
    if isinstance(value, bool) or value is None:
        return None
    if isinstance(value, (int, float)):
        return value
    if isinstance(value, str):
        try:
            num = float(value.strip())
        except (TypeError, ValueError):
            return None
        return int(num) if num.is_integer() else num
    return None


def _coerce_schema_bool(value: Any) -> bool | None:
    if isinstance(value, bool):
        return value
    if isinstance(value, str):
        low = value.strip().lower()
        if low in ("true", "false"):
            return low == "true"
    return None


def _harden_schema_keywords(schema: Any) -> Any:
    """递归纠偏 JSON Schema 关键字类型并清理无效值，返回新字典（不修改入参）。"""
    if not isinstance(schema, dict):
        return schema
    s = dict(schema)

    if isinstance(s.get("properties"), dict):
        s["properties"] = {
            k: _harden_schema_keywords(v) if isinstance(v, dict) else v
            for k, v in s["properties"].items()
        }
    for def_key in ("$defs", "definitions"):
        if isinstance(s.get(def_key), dict):
            s[def_key] = {
                k: _harden_schema_keywords(v) if isinstance(v, dict) else v
                for k, v in s[def_key].items()
            }
    if isinstance(s.get("items"), dict):
        s["items"] = _harden_schema_keywords(s["items"])
    elif isinstance(s.get("items"), list):
        s["items"] = [_harden_schema_keywords(v) if isinstance(v, dict) else v for v in s["items"]]
    for comb in ("anyOf", "oneOf", "allOf"):
        if isinstance(s.get(comb), list):
            s[comb] = [_harden_schema_keywords(v) if isinstance(v, dict) else v for v in s[comb]]

    for key in _SCHEMA_NUMERIC_KEYS:
        if key in s:
            num = _coerce_schema_number(s[key])
            if num is None:
                s.pop(key, None)
            else:
                s[key] = num
    for key in _SCHEMA_BOOLEAN_KEYS:
        if key in s:
            flag = _coerce_schema_bool(s[key])
            if flag is None:
                s.pop(key, None)
            else:
                s[key] = flag
    for key in _SCHEMA_STRING_KEYS:
        if key in s:
            val = s[key]
            if val is None:
                s.pop(key, None)
            elif not isinstance(val, str):
                s[key] = str(val)

    if "additionalProperties" in s:
        extra = s["additionalProperties"]
        if isinstance(extra, dict):
            s["additionalProperties"] = _harden_schema_keywords(extra)
        else:
            flag = _coerce_schema_bool(extra)
            if flag is None:
                s.pop("additionalProperties", None)
            else:
                s["additionalProperties"] = flag

    for list_key in ("enum", "examples"):
        if list_key in s and not isinstance(s[list_key], list):
            s.pop(list_key, None)

    for k in [k for k, v in s.items() if v is None]:
        s.pop(k, None)
    return s


def _harden_tools_schema(tools: Any) -> Any:
    """对 tools 列表逐项做 Schema 关键字类型纠偏（不修改入参）。"""
    if not isinstance(tools, list):
        return tools
    out = []
    for t in tools:
        if not isinstance(t, dict):
            out.append(t)
            continue
        t_copy = dict(t)
        fn = t_copy.get("function")
        if isinstance(fn, dict):
            fn_copy = dict(fn)
            if "description" in fn_copy:
                if fn_copy["description"] is None:
                    fn_copy.pop("description", None)
                elif not isinstance(fn_copy["description"], str):
                    fn_copy["description"] = str(fn_copy["description"])
            if isinstance(fn_copy.get("parameters"), dict):
                fn_copy["parameters"] = _harden_schema_keywords(fn_copy["parameters"])
            t_copy["function"] = fn_copy
        out.append(t_copy)
    return out

# ---------------------------------------------------------------------------
# FastAPI 应用
# ---------------------------------------------------------------------------

CONFIG: dict = {"host": "127.0.0.1", "port": 8787, "api_key": "",
                "cred": None, "log_path": None, "log_level": "info",
                "log_payloads": False, "usage_log": None, "unsafe_expose": False,
                # 请求快照（调试 Tab 数据源）：默认开启，留最近 snapshots_keep 条
                "snapshots": _env_compat("SNAPSHOTS", "1").lower() in ("1", "true", "yes"),
                "snapshots_keep": _env_int("SNAPSHOTS_KEEP", 200),
                "snapshots_log": None,
                "desensitize": False, "wsl": False, "scan_all_users": False,
                # 多账号凭据轮换：默认 off 关闭；failover (限流自动故障转移) / roundrobin (按请求轮询分摊)
                "rotate_mode": _env_compat("ROTATE_MODE", "off").lower(),
                "rotate_count": _env_int("ROTATE_COUNT", 1),
                # 流式 tool_calls 损坏防御（实验性阻塞聚合重试）：默认关闭（优先原生真流式透传，杜绝 60s/140s 超时）
                # 可通过 --repair-stream-tools 或环境变量 WORKBUDDY2API_REPAIR_STREAM_TOOLS=1 开启（兼容旧名 CODEBUDDY2OPENAI_*）
                "repair_stream_tools": _env_compat("REPAIR_STREAM_TOOLS", "0").lower() in ("1", "true", "yes"),
                # 剥掉流式 delta 里的空 content:""/reasoning_content:""（GLM reasoning 周期
                # 会被 AI SDK 当成"文本开始"提前掐断，产生上百个碎片 Thought 块）。
                # 借鉴 DistPub/workbuddy2api；WORKBUDDY_STRIP_EMPTY_DELTA=0 关闭。
                "strip_empty_delta": os.environ.get("WORKBUDDY_STRIP_EMPTY_DELTA", "1") not in ("0", "false", "no"),
                # 流式推理净化与穿插解耦：实时流式下发 reasoning，并在 tool_calls 参数流中剥离混入的 reasoning
                # （避免工具参数 JSON 被截断/污染）。WORKBUDDY_COALESCE_REASONING=0 关闭。
                "coalesce_reasoning": os.environ.get("WORKBUDDY_COALESCE_REASONING", "1") not in ("0", "false", "no"),
                # 多账号故障转移重试时的防风控微抖动（Jitter 0.5~1.2s，避免同设备同 IP 毫秒级突发请求）
                "failover_jitter": _env_compat("FAILOVER_JITTER", "1").lower() not in ("0", "false", "no"),
                # Codex 长上下文投影压缩：默认 safe / off (False) 保持完整语义无损；
                # 需明确通过 --optimize-context 或 WORKBUDDY2API_OPTIMIZE_CONTEXT=1 或请求体 optimize_context: true 显式开启
                "optimize_context": _env_compat("OPTIMIZE_CONTEXT", "0").lower() in ("1", "true", "yes")}  # cred: CredentialManager | None

# 并发削峰与流量节奏平滑器（模型级间隔默认开启：单模型脉冲同样被平滑）
_REQUEST_PACER = RequestPacer(
    max_concurrency=_env_int("MAX_CONCURRENCY", 5),
    min_interval_ms=_env_float("MIN_INTERVAL_MS", 50.0),
    by_model=True,
) if RequestPacer else None


def _get_pacer():
    """返回共享 pacer：先热读 settings.json 同步间隔策略（改完即生效）。

    max_concurrency 涉及信号量重建，改动仍需重启内核；间隔与 by_model 热生效。
    """
    if _REQUEST_PACER is None:
        return None
    try:
        disk = load_app_settings() or {}
    except Exception:
        return _REQUEST_PACER
    iv = disk.get("pacer_min_interval_ms")
    try:
        iv = max(0.0, float(iv)) if iv is not None else None
    except (TypeError, ValueError):
        iv = None
    bm = disk.get("pacer_by_model", True)
    if isinstance(bm, str):
        bm = bm.lower() in ("1", "true", "yes")
    else:
        bm = bool(bm)
    _REQUEST_PACER.sync_limits(min_interval_ms=iv, by_model=bm)
    return _REQUEST_PACER

# 后台主动令牌续期任务
_TOKEN_REFRESHER: Optional[Any] = None

# 热路径共享连接池：按 (timeout, client 类) 复用，避免逐请求建池重复 TLS 握手。
# key 带上 httpx.AsyncClient 类对象——测试 monkeypatch 换类后自动隔离，
# fake 实例不会泄漏到其他用例；生产环境类对象恒定，即单例复用。
# P1 优化：timeout=300 拆为分段超时，避免 connect 阶段被长读超时拖住。
# P0 深度加固（外部架构审查采纳）：针对长思考模型（DeepSeek R1/o1/Claude 思考模式），
# read 默认提升至 300.0s（5分钟），支持环境变量覆盖，消灭思考静默期被误杀假死缺陷；
# write 提升至 30.0s 保护大上下文上传，pool 提升至 10.0s 避免慢连接挤占打爆连接池。
def _get_default_shared_timeout() -> httpx.Timeout:
    env_read = _env_compat("STREAM_READ_TIMEOUT", "")
    try:
        read_timeout = float(env_read) if env_read else 300.0
    except (ValueError, TypeError):
        read_timeout = 300.0
    return httpx.Timeout(connect=5.0, read=read_timeout, write=30.0, pool=10.0)


_SHARED_TIMEOUT_DEFAULT = _get_default_shared_timeout()
_SHARED_CLIENTS: dict = {}
_SHARED_CLIENTS_LOCK = threading.Lock()


def _normalize_shared_timeout(timeout):
    """将历史入参 300 / None / Timeout 统一归一为 httpx.Timeout 或 None。"""
    if timeout is None:
        return None
    if isinstance(timeout, httpx.Timeout):
        return timeout
    if isinstance(timeout, (int, float)):
        # 历史 5 处调用均为 timeout=300，现收敛为分段超时（connect 5s / read 300s / write 30s / pool 10s）
        if timeout == 300 or timeout == 300.0:
            return _SHARED_TIMEOUT_DEFAULT
        return httpx.Timeout(connect=5.0, read=float(timeout), write=30.0, pool=10.0)
    return _SHARED_TIMEOUT_DEFAULT


def _timeout_key(t):
    if t is None:
        return (None,)
    if isinstance(t, httpx.Timeout):
        return (t.connect, t.read, t.write, t.pool)
    return (str(t),)


def _shared_client(timeout=_SHARED_TIMEOUT_DEFAULT):
    norm = _normalize_shared_timeout(timeout)
    key = (_timeout_key(norm), httpx.AsyncClient)
    with _SHARED_CLIENTS_LOCK:
        c = _SHARED_CLIENTS.get(key)
        if c is None or getattr(c, "is_closed", False):
            c = httpx.AsyncClient(timeout=norm)
            _SHARED_CLIENTS[key] = c
        return c


@asynccontextmanager
async def _shared_client_ctx(timeout=_SHARED_TIMEOUT_DEFAULT):
    """共享池的 async-with 包装：只为零缩进替换建池点，从不关闭共享实例。"""
    yield _shared_client(timeout)


async def _aclose_shared_clients():
    """lifespan shutdown 关闭共享池（测试不走 lifespan，无需清理）。"""
    with _SHARED_CLIENTS_LOCK:
        clients = list(_SHARED_CLIENTS.values())
        _SHARED_CLIENTS.clear()
    for c in clients:
        try:
            aclose = getattr(c, "aclose", None)
            if aclose is not None:
                await aclose()
        except Exception:
            pass


@asynccontextmanager
async def lifespan(app: FastAPI):
    global _TOKEN_REFRESHER
    if BackgroundTokenRefresher is not None:
        cred = CONFIG.get("cred")
        if cred is not None:
            _TOKEN_REFRESHER = BackgroundTokenRefresher(
                credential_manager=cred,
                check_interval_seconds=_env_float("REFRESH_INTERVAL", 300.0),
                threshold_seconds=_env_float("REFRESH_THRESHOLD", 1800.0),
            )
            _TOKEN_REFRESHER.start()
            _log("后台主动令牌续期任务已启动 (巡检间隔: 300s, 提前续期阈值: 1800s)")
    yield
    if _TOKEN_REFRESHER is not None:
        await _TOKEN_REFRESHER.stop()
        _TOKEN_REFRESHER = None
        _log("后台主动令牌续期任务已停止")
    await _aclose_shared_clients()


app = FastAPI(title="workbuddy2api", version="2.0", lifespan=lifespan)


# ---------------------------------------------------------------------------
# Host 校验（防 DNS rebinding）
# ---------------------------------------------------------------------------

# 仅允许本机回环主机名（Host 头可带端口后缀，IPv6 允许方括号形式）
_ALLOWED_HOSTS = {"127.0.0.1", "localhost", "::1"}


def _is_loopback_host(host: str) -> bool:
    """判定是否为本机回环主机名或 IP。"""
    h = (host or "").strip().lower()
    if h in {"127.0.0.1", "localhost", "::1"}:
        return True
    try:
        return ipaddress.ip_address(h).is_loopback
    except ValueError:
        return False


def _extract_hostname(host_header: str) -> str:
    """从 Host 头提取纯主机名，兼容 host:port 与 [::1]:port 两种形式。"""
    host = host_header.strip().lower()
    if host.startswith("["):
        end = host.find("]")
        return host[1:end] if end != -1 else host
    if host.count(":") == 1:  # host:port（裸 IPv6 不会恰好只有一个冒号）
        return host.split(":", 1)[0]
    return host


class LocalHostOnlyMiddleware(BaseHTTPMiddleware):
    """校验 Host 头，防 DNS rebinding。

    当绑定在回环地址时强制限制 Host 必须为回环主机名（防浏览器端 DNS rebinding 攻击）。
    对 /health 与 /v1/* 全部生效；GUI/CLI 正常用法 Host 均为本机回环，无行为变化。
    """

    async def dispatch(self, request: Request, call_next):
        bind_host = CONFIG.get("host", "127.0.0.1")
        if _is_loopback_host(bind_host):
            host_header = request.headers.get("host") or ""
            if not _is_loopback_host(_extract_hostname(host_header)):
                return JSONResponse(
                    status_code=403,
                    content={"error": {"message": f"forbidden host: {host_header}",
                                       "type": "invalid_host"}},
                )
        return await call_next(request)


# ---------------------------------------------------------------------------
# Origin 校验（防浏览器跨站请求）
# ---------------------------------------------------------------------------
# 威胁模型：用户浏览器里打开的任意外网网页，都能向 http://127.0.0.1:<port> 发起跨域请求。
#   - application/json / 自定义头的请求会先触发 CORS 预检；本网关不返回任何 CORS 头，预检必败；
#   - 但「简单请求」（POST + text/plain 或表单类型）不预检、会直达服务端：页面读不到响应，
#     却能触发副作用（消耗额度的 /v1/* 调用、POST /api/checkin/claim 等）。
# Host 校验防不住这一类——由恶意页面直接发起时 Host 本来就是 127.0.0.1（那是防 DNS rebinding 的）。
# 浏览器对所有跨域 POST 都会带 Origin 头，且页面脚本无法伪造或删除它，故按 Origin 拦截是可靠的。
#
# 规则（仅在绑定回环地址时生效，与 LocalHostOnlyMiddleware 一致；开放局域网时已强制要求 API 密钥）：
#   - 无 Origin 头 → 放行（curl / Codex CLI / Claude Code CLI / Hermes Agent 等原生客户端不发 Origin）；
#   - 有 Origin 头 → 必须是本机回环页面 / 本机 WebView / 浏览器扩展，或被
#     WORKBUDDY2API_ALLOWED_ORIGINS 显式放行；
#   - 其余一律 403。字面量 "null"（沙箱 iframe / file:// / data: 页面都会产生，攻击者可轻易构造）
#     默认同样拒绝。
# 局限：浏览器发起的「无 Origin」跨站 GET（如 <img src>）不在此防线内；网关所有 GET 端点均为只读。

# 非 http(s) 的可信来源：scheme → 允许的主机名（None 表示任意，如扩展 ID）
_ORIGIN_SCHEME_HOSTS: dict = {
    "tauri": frozenset({"localhost"}),  # Tauri WebView（macOS / Linux）：tauri://localhost
    "chrome-extension": None,           # Chromium 扩展页面：chrome-extension://<扩展 ID>
}
# Tauri v2 在 Windows / Android 上的 WebView 来源是 http(s)://tauri.localhost
_ORIGIN_TAURI_HOST = "tauri.localhost"
# 合法 Origin 只含可见 ASCII（IDN 走 punycode）：空值 / 超长 / 含空白或控制字符一律视为畸形
_ORIGIN_SAFE_RE = re.compile(r"[\x21-\x7e]{1,2048}")


def _extra_allowed_origins() -> frozenset:
    """WORKBUDDY2API_ALLOWED_ORIGINS：逗号分隔的额外放行来源（精确匹配，不支持通配符）。

    用于 Electron（file:// 页面会发 "null"）、局域网自建 Web UI 等默认规则之外的合法浏览器客户端。
    字面量 "null" 需在此显式列出才会放行——这等于信任所有沙箱 iframe，风险自担。
    兼容旧名 CODEBUDDY2OPENAI_ALLOWED_ORIGINS。
    """
    raw = _env_compat("ALLOWED_ORIGINS", "")
    return frozenset(item.strip().lower().rstrip("/") for item in raw.split(",") if item.strip())


def _is_allowed_origin(origin: str) -> bool:
    """判定 Origin 头是否可信。纯函数：只看 scheme 与解析出的主机名，绝不做字符串前缀匹配
    （否则 http://localhost.evil.com、http://localhost@evil.com 会被放行）。"""
    origin = (origin or "").strip()
    if not _ORIGIN_SAFE_RE.fullmatch(origin):
        return False
    if origin.lower().rstrip("/") in _extra_allowed_origins():
        return True
    try:
        parts = urlsplit(origin)
        _ = parts.port  # 端口非法（:abc、:99999）时抛 ValueError
    except ValueError:
        return False
    host = parts.hostname or ""
    scheme = parts.scheme.lower()
    if not scheme or not host or "@" in parts.netloc:
        return False  # 无 scheme / 无主机 / 带 userinfo（浏览器绝不会这样发）
    if parts.path not in ("", "/") or parts.query or parts.fragment:
        return False  # 浏览器发出的 Origin 只有 scheme://host[:port]
    if scheme in ("http", "https"):
        return _is_loopback_host(host) or host == _ORIGIN_TAURI_HOST
    if scheme in _ORIGIN_SCHEME_HOSTS:
        allowed = _ORIGIN_SCHEME_HOSTS[scheme]
        return allowed is None or host in allowed
    return False


async def _send_403_origin(send, origin: str) -> None:
    """下发 403（错误体形状与 Host 校验的 invalid_host 一致；回显的 Origin 已截断并转义）。"""
    shown = origin if len(origin) <= 100 else origin[:100] + "..."
    payload = {
        "error": {
            "message": f"forbidden origin: {shown}",
            "type": "invalid_origin",
            "hint": "cross-site browser requests are blocked; "
                    "list trusted origins in WORKBUDDY2API_ALLOWED_ORIGINS (comma-separated)",
        }
    }
    body = json.dumps(payload).encode("utf-8")  # ensure_ascii 默认开启：回显内容一律转义
    await send({
        "type": "http.response.start",
        "status": 403,
        "headers": [
            (b"content-type", b"application/json; charset=utf-8"),
            (b"content-length", str(len(body)).encode("ascii")),
        ],
    })
    await send({"type": "http.response.body", "body": body, "more_body": False})


class OriginGuardMiddleware:
    """拒绝来自不可信站点的浏览器跨域请求（规则与威胁模型见上方注释）。

    纯 ASGI 实现（而非 BaseHTTPMiddleware）：不包装响应流，不影响 SSE 流式透传。
    注册为最外层，跨站请求在 RequestBodyLimitMiddleware 缓冲 body 之前就被拒绝。
    仅处理 http scope；lifespan 等其它 scope 原样透传。
    """

    def __init__(self, app):
        self.app = app

    async def __call__(self, scope, receive, send):
        if scope.get("type") != "http" or not _is_loopback_host(CONFIG.get("host", "127.0.0.1")):
            return await self.app(scope, receive, send)
        # 逐个检查所有 Origin 头：任一不可信即拒绝（浏览器只会发一个，多值必为非浏览器构造）
        for key, value in (scope.get("headers") or []):
            if key == b"origin":
                origin = value.decode("latin-1")
                if not _is_allowed_origin(origin):
                    _log(f"拒绝跨站请求: {scope.get('method')} {scope.get('path')} "
                         f"Origin={origin[:100]!r}")
                    return await _send_403_origin(send, origin)
        return await self.app(scope, receive, send)


_BODY_LIMIT_PATHS = frozenset({"/v1/chat/completions", "/v1/messages", "/v1/responses"})


async def _send_413(send, path: str, size: int) -> None:
    """向客户端下发标准 413 响应（OpenAI / Anthropic 两套错误体）。"""
    message = (
        f"request body size ({size} bytes) exceeds limit of "
        f"{MAX_BODY_BYTES} bytes ({MAX_BODY_MB:g} MB)"
    )
    if path == "/v1/messages":
        payload = {
            "type": "error",
            "error": {"type": "invalid_request_error", "message": message},
        }
    else:
        payload = {
            "error": {
                "message": message,
                "type": "invalid_request_error",
                "code": "request_body_too_large",
            }
        }
    body = json.dumps(payload, ensure_ascii=False).encode("utf-8")
    await send({
        "type": "http.response.start",
        "status": 413,
        "headers": [
            (b"content-type", b"application/json; charset=utf-8"),
            (b"content-length", str(len(body)).encode("ascii")),
        ],
    })
    await send({"type": "http.response.body", "body": body, "more_body": False})


class RequestBodyLimitMiddleware:
    """请求体大小防护（真正在 ASGI receive 层按块熔断，防 OOM）。

    借鉴 linguo2625469/workbuddy2api-panel 的 413 语义，但**不使用**
    BaseHTTPMiddleware + `request.body()` 的实现——那样必须等巨型 body 全部
    读进内存后才能发现超限，防不住 chunked 编码的无 Content-Length 大包。

    本实现两级守卫：
      ① `Content-Length` 快速拒绝：零读取成本，直接 413；
      ② 在 receive 通道上按块累计：累计字节一旦超过 MAX_BODY_BYTES 立即
         中止读取并返回 413，不等 body 读完，杜绝内存放大。
    超限报文不转发上游、不触发切号、不污染账号状态。
    """

    def __init__(self, app):
        self.app = app

    async def __call__(self, scope, receive, send):
        if scope.get("type") != "http" or scope.get("method") not in ("POST", "PUT"):
            return await self.app(scope, receive, send)
        path = scope.get("path", "")
        if path not in _BODY_LIMIT_PATHS:
            return await self.app(scope, receive, send)

        # ① Content-Length 快速拒绝
        for key, value in (scope.get("headers") or []):
            if key == b"content-length":
                try:
                    declared = int(value)
                except ValueError:
                    break
                if declared > MAX_BODY_BYTES:
                    return await _send_413(send, path, declared)
                break

        # ② 按块累计，超限立即熔断（不等 request.body() 读完）
        buffered = bytearray()
        more_body = True
        while more_body:
            message = await receive()
            if message.get("type") == "http.disconnect":
                return
            buffered.extend(message.get("body", b""))
            if len(buffered) > MAX_BODY_BYTES:
                return await _send_413(send, path, len(buffered))
            more_body = bool(message.get("more_body", False))

        # ③ 回放已校验的 body 给下游应用，之后透传原始 receive（保留断开检测）
        replayed = False

        async def replay_receive():
            nonlocal replayed
            if not replayed:
                replayed = True
                return {"type": "http.request", "body": bytes(buffered), "more_body": False}
            return await receive()

        return await self.app(scope, replay_receive, send)


app.add_middleware(LocalHostOnlyMiddleware)
app.add_middleware(RequestBodyLimitMiddleware)


class RestrictionHoldMiddleware:
    """11140 风控连坐：全池暂停期间快速失败，不再拿账号去试。

    背景见 `_note_account_restriction` 的注释。只挂三条对话入口（11140 是 chat 返回的，
    /health、/api/* 与模型清单不受影响），返回 503 + Retry-After，按协议各自成形：
    Anthropic 客户端不认 OpenAI 错误体，混用会被当成协议错误。
    """

    _PATHS = {"/v1/chat/completions", "/v1/messages", "/v1/responses"}

    def __init__(self, app):
        self.app = app

    async def __call__(self, scope, receive, send):
        if scope.get("type") != "http" or scope.get("path") not in self._PATHS:
            return await self.app(scope, receive, send)
        remain = _restriction_hold_remaining()
        if remain <= 0:
            return await self.app(scope, receive, send)
        secs = int(remain + 0.999)
        message = (
            f"upstream restricted several accounts recently (code 11140); dispatch paused "
            f"for {secs}s to avoid further bans — do not rotate accounts or retry in a loop"
        )
        if scope.get("path") == "/v1/messages":
            payload = {"type": "error", "error": {"type": "api_error", "message": message}}
        else:
            payload = {
                "error": {
                    "message": message,
                    "type": "api_error",
                    "code": "account_restricted_hold",
                }
            }
        body = json.dumps(payload, ensure_ascii=False).encode("utf-8")
        headers = [
            (b"content-type", b"application/json; charset=utf-8"),
            (b"retry-after", str(secs).encode("ascii")),
            (b"content-length", str(len(body)).encode("ascii")),
            (b"x-workbuddy-restriction-hold", b"1"),
        ]
        await send({"type": "http.response.start", "status": 503, "headers": headers})
        await send({"type": "http.response.body", "body": body, "more_body": False})


app.add_middleware(RestrictionHoldMiddleware)
# 最后注册 = 最外层（Starlette 后注册者先执行）：跨站请求在读取 body 之前就被拒绝
app.add_middleware(OriginGuardMiddleware)


# ---------------------------------------------------------------------------
# 日志（写文件）
# ---------------------------------------------------------------------------

_LOG_LOCK = threading.Lock()


_RE_BEARER = re.compile(r'(Bearer\s+)[A-Za-z0-9_\-\.\+/=]{8,}', re.IGNORECASE)
_RE_SENSITIVE_KEYS = re.compile(
    r'("?(?:accessToken|refreshToken|token|api[_-]?key|password|atRestSecretKey)"?\s*[:=]\s*["\']?)[^"\'\s,{}]+(["\']?)',
    re.IGNORECASE,
)


def _sanitize_log_text(text: str) -> str:
    """脱敏日志中的 Token、密钥和敏感认证头。"""
    text = _RE_BEARER.sub(r'\1***', text)
    return _RE_SENSITIVE_KEYS.sub(r'\1***\2', text)


def _log(msg: str, level: str = "info"):
    """写一行日志到 CONFIG['log_path'] 指定的文件（追加，带时间戳）。

    支持 info / debug / trace 三级过滤与敏感字段自动脱敏。
    未设置 log_path 则直接丢弃。
    """
    path = CONFIG.get("log_path")
    if not path:
        return
    current_level = (CONFIG.get("log_level") or "info").lower()
    level_order = {"info": 1, "debug": 2, "trace": 3}
    if level_order.get(level.lower(), 1) > level_order.get(current_level, 1):
        return
    clean_msg = _sanitize_log_text(msg)
    line = f"[{time.strftime('%Y-%m-%d %H:%M:%S')}] [{level.upper()}] {clean_msg}\n"
    try:
        with _LOG_LOCK:
            with open(path, "a", encoding="utf-8") as f:
                f.write(line)
    except OSError:
        pass  # 日志失败不应影响主流程


def _log_payload(msg: str):
    """记录完整请求/响应 body 或原始 SSE。
    必须显式指定 --log-payloads（或环境变量 WORKBUDDY2API_LOG_PAYLOADS=1，兼容旧名 CODEBUDDY2OPENAI_LOG_PAYLOADS）
    且 log_level 为 trace 时才会落盘，防止高级调试模式下将长会话 Prompt 正文写入日志文件。
    """
    if CONFIG.get("log_payloads"):
        _log(msg, level="trace")


def _truncate(s: str, n: int = 80) -> str:
    s = str(s).replace("\n", " ").strip()
    return s[:n] + ("…" if len(s) > n else "")


# ---------------------------------------------------------------------------
# 用量统计（--usage-log / 环境变量 WORKBUDDY2API_USAGE_LOG，兼容旧名 CODEBUDDY2OPENAI_USAGE_LOG）
# 每个聊天请求（流式与非流式）完成时追加一行 JSONL，供桌面端 usage_summary 聚合。
# 铁律：统计写盘整体 try/except 静默失败，任何异常不得影响请求本身的响应。
# ---------------------------------------------------------------------------

_USAGE_LOCK = threading.Lock()

# 用量内存 ring：(ts, model, ok, tokens, error) 瘦元组，上限 5 万条（约数 MB）。
# JSONL 仍是持久化真源（桌面端直接读文件）；ring 只做聚合加速 + 外部写入同步。
_USAGE_RING_MAX = 50000
_USAGE_RING: collections.deque = collections.deque(maxlen=_USAGE_RING_MAX)
_USAGE_RING_SOURCE: str = ""
_USAGE_RING_POS: int = 0


def _parse_usage_line(line: str):
    """JSONL 行 → 瘦元组 (ts, model, ok, tokens, error)，非法行返回 None。"""
    line = line.strip()
    if not line:
        return None
    try:
        rec = json.loads(line)
    except Exception:
        return None
    if not rec.get("ts"):
        return None
    tokens = (_usage_int(rec.get("input_tokens")) or 0) + (_usage_int(rec.get("output_tokens")) or 0)
    return (rec.get("ts"), rec.get("model"), bool(rec.get("ok")), tokens, rec.get("error"))


def _sync_usage_ring_locked():
    """调用方须持有 _USAGE_LOCK。路径切换→清空重载；同路径→按 size 尾部增量读；截断→重读。"""
    global _USAGE_RING_SOURCE, _USAGE_RING_POS
    path = CONFIG.get("usage_log") or ""
    if _USAGE_RING_SOURCE != path:
        _USAGE_RING.clear()
        _USAGE_RING_POS = 0
        _USAGE_RING_SOURCE = path
    if not path or not os.path.exists(path):
        return
    try:
        size = os.path.getsize(path)
    except OSError:
        return
    start = _USAGE_RING_POS if size >= _USAGE_RING_POS else 0
    if start == size:
        return  # 无新增，直接命中内存
    if start == 0:
        _USAGE_RING.clear()
    try:
        enc = "utf-8-sig" if start == 0 else "utf-8"
        with open(path, "r", encoding=enc) as f:
            f.seek(start)
            for line in f:
                rec = _parse_usage_line(line)
                if rec is not None:
                    _USAGE_RING.append(rec)
            _USAGE_RING_POS = f.tell()
    except Exception:
        _USAGE_RING_POS = 0  # 下次全量重读，避免半截重复


def _usage_int(v) -> int | None:
    """token 数规范化：可转 int 的返回 int，缺失/非法一律 None（契约允许 null）。"""
    try:
        return int(v) if v is not None else None
    except (TypeError, ValueError):
        return None


def _usage_cache_counts(usage) -> tuple[int | None, int | None]:
    """从上游 usage 提取提示词缓存读数，返回 (read, write)。

    上游（CodeBuddy 后端）实测**同义多命名**下发，按「精确优先、名称兜底」取值：
      · read  = `prompt_cache_hit_tokens` | `prompt_tokens_details.cached_tokens` |
                `input_tokens_details.cached_tokens` | `cache_read_input_tokens` |
                `cache_read_tokens` | `cached_tokens` | `cache`
      · write = `prompt_cache_write_tokens` | `cache_creation_input_tokens` |
                `cache_write_tokens` | `cache_creation_tokens` |
                `prompt_tokens_details.cache_write_tokens` | `input_tokens_details.cache_write_tokens`

    兼容防遮蔽与零值保留语义：
      · 若某个同义字段误发 0 而另一权威/详细字段带有正整数（如顶层 `prompt_cache_hit_tokens: 0`
        并发 `prompt_tokens_details.cached_tokens: 60`），取首个正整数（同时保留同为正数时的专用字段优先）；
      · 若候选全为 0，明确返回 0（确实一次未命中）；
      · ⚠️ 两者全缺失一律返回 None，**绝不合成 0**，避免缓存命中率出现假分母。
    """
    if not isinstance(usage, dict):
        return None, None
    details = usage.get("prompt_tokens_details")
    details = details if isinstance(details, dict) else {}
    in_details = usage.get("input_tokens_details")
    in_details = in_details if isinstance(in_details, dict) else {}

    def _pick(candidates) -> int | None:
        zero_seen = False
        for raw in candidates:
            if isinstance(raw, bool):
                continue
            val = _usage_int(raw)
            if val is None or val < 0:
                continue
            if val > 0:
                return val
            zero_seen = True
        return 0 if zero_seen else None

    read = _pick((
        usage.get("prompt_cache_hit_tokens"),
        details.get("cached_tokens"),
        in_details.get("cached_tokens"),
        usage.get("cache_read_input_tokens"),
        usage.get("cache_read_tokens"),
        usage.get("cached_tokens"),
        usage.get("cache"),
    ))
    write = _pick((
        usage.get("prompt_cache_write_tokens"),
        usage.get("cache_creation_input_tokens"),
        usage.get("cache_write_tokens"),
        usage.get("cache_creation_tokens"),
        details.get("cache_write_tokens"),
        in_details.get("cache_write_tokens"),
    ))
    return read, write


def _record_usage(model: str, ok: bool, t0: float, *,
                  input_tokens=None, output_tokens=None,
                  ttft_ms=None, error=None,
                  retry_count: int = 0, retry_reason: str | None = None,
                  requested_model: str | None = None,
                  fallback_reason: str | None = None,
                  cache_read_tokens=None, cache_write_tokens=None,
                  snapshot_resp: str | None = None):
    """向 CONFIG['usage_log'] 追加一行用量统计（JSONL，append 模式，每行写完即落盘）。

    行格式：{"ts": <epoch毫秒>, "model": str, "ok": bool, "input_tokens": int|null,
             "output_tokens": int|null, "latency_ms": int, "ttft_ms": int|null,
             "error": str|null, "retry_count": int, "retry_reason": str|null}
    若发生降级（requested_model != model），附带 requested_model / actual_model / fallback_reason。
    上游下发提示词缓存读数时附带 cache_read_tokens / cache_write_tokens
    （**缺失不写该键**——与「命中 0」语义不同，见 `_usage_cache_counts`）。
    未启用 --usage-log 时直接丢弃；写入任何异常一律静默吞掉，绝不影响请求响应。
    快照腿独立于用量开关：只要入口设置了快照上下文即落快照。
    """
    try:
        _snap_ctx = _SNAP_CTX.get()
    except Exception:
        _snap_ctx = None
    if _snap_ctx:
        _record_snapshot(_snap_ctx[0], model, ok, t0,
                         request_body=_snap_ctx[1], error=error,
                         response_excerpt=snapshot_resp)
    global _USAGE_RING_POS
    path = CONFIG.get("usage_log")
    if not path:
        return
    try:
        rec = {
            "ts": int(time.time() * 1000),
            "model": model,
            "ok": bool(ok),
            "input_tokens": _usage_int(input_tokens),
            "output_tokens": _usage_int(output_tokens),
            "latency_ms": int((time.time() - t0) * 1000) if t0 else 0,
            "ttft_ms": _usage_int(ttft_ms),
            "error": (_truncate(str(error), 200) if error else None),
            "retry_count": int(retry_count or 0),
            "retry_reason": (_truncate(str(retry_reason), 100) if retry_reason else None),
        }
        if requested_model and requested_model != model:
            rec["requested_model"] = requested_model
            rec["actual_model"] = model
            if fallback_reason:
                rec["fallback_reason"] = fallback_reason
        # 提示词缓存读数：仅在拿到时附键（缺失 = 上游未告知 ≠ 命中 0）
        _cr = _usage_int(cache_read_tokens)
        _cw = _usage_int(cache_write_tokens)
        if _cr is not None:
            rec["cache_read_tokens"] = _cr
        if _cw is not None:
            rec["cache_write_tokens"] = _cw
        with _USAGE_LOCK:  # 并发请求下保证逐行完整追加
            _sync_usage_ring_locked()  # 先吸纳外部直接写盘的行，再追加本行
            with open(path, "a", encoding="utf-8") as f:
                f.write(json.dumps(rec, ensure_ascii=False) + "\n")
                f.flush()  # 每行写完立即刷出，读取方（桌面端）可立即看到
            _USAGE_RING.append((rec["ts"], model, bool(ok),
                                (_usage_int(input_tokens) or 0) + (_usage_int(output_tokens) or 0),
                                rec["error"]))
            try:
                _USAGE_RING_POS = os.path.getsize(path)
            except OSError:
                pass
    except Exception:
        pass  # 统计失败不影响主流程


_SNAP_LOCK = threading.Lock()
_SNAP_LINE_COUNT: int = -1

# 快照上下文（任务局部）：三聊天端点入口 set(端点, 原始请求体），
# _record_usage 在所有完成路径统一透传落快照——错误路径无需逐个手工接线。
_SNAP_CTX: ContextVar = ContextVar("wb2api_snap_ctx", default=None)


def _snap_context(endpoint: str, request_body):
    """设置本请求的快照上下文（任务局部，不跨请求泄漏）。"""
    try:
        _SNAP_CTX.set((endpoint, request_body))
    except Exception:
        pass


def _snapshot_excerpt(collected) -> str | None:
    """从上游聚合响应提取调试摘要：content → reasoning_content → 裁断 dump。"""
    try:
        if isinstance(collected, dict):
            choices = collected.get("choices") or []
            if choices and isinstance(choices[0], dict):
                msg = choices[0].get("message") or {}
                text = msg.get("content") or msg.get("reasoning_content") or ""
                if text:
                    return _truncate(str(text), 4000)
        return _truncate(json.dumps(collected, ensure_ascii=False, default=str), 4000)
    except Exception:
        return None


def _record_snapshot(endpoint, model, ok, t0, *,
                     request_body=None, response_excerpt=None,
                     error=None, replay=False):
    """追加一条请求快照到 CONFIG['snapshots_log']（JSONL），返回快照 id。

    未启用 snapshots 开关或未配路径时返回 None；任何异常静默吞掉，
    绝不影响主流程。请求体经 _sanitize_log_text 脱敏后截断 32KB，
    响应摘要截断 4KB。超过 2*keep 行时回写保留最后 keep 行（轮转）。
    """
    if not CONFIG.get("snapshots"):
        return None
    path = CONFIG.get("snapshots_log") or ""
    if not path:
        return None
    try:
        sid = uuid.uuid4().hex[:12]
        try:
            body_text = _sanitize_log_text(
                json.dumps(request_body or {}, ensure_ascii=False, default=str))
        except Exception:
            body_text = "{}"
        if len(body_text) > 32768:
            body_text = body_text[:32768] + "…[truncated]"
        try:
            req_obj = json.loads(body_text)
        except Exception:
            req_obj = {"_raw": body_text[:32768]}
        rec = {
            "id": sid,
            "ts": int(time.time() * 1000),
            "endpoint": endpoint,
            "model": model,
            "ok": bool(ok),
            "latency_ms": int((time.time() - t0) * 1000) if t0 else 0,
            "req": req_obj,
            "resp": (_truncate(str(response_excerpt), 4000) if response_excerpt else None),
            "error": (_truncate(str(error), 500) if error else None),
            "replay": bool(replay),
        }
        keep = int(CONFIG.get("snapshots_keep") or 200)
        global _SNAP_LINE_COUNT
        with _SNAP_LOCK:
            with open(path, "a", encoding="utf-8") as f:
                f.write(json.dumps(rec, ensure_ascii=False) + "\n")
            if _SNAP_LINE_COUNT < 0:
                try:
                    with open(path, "r", encoding="utf-8") as fh:
                        _SNAP_LINE_COUNT = sum(1 for _ in fh)
                except OSError:
                    _SNAP_LINE_COUNT = 1
            else:
                _SNAP_LINE_COUNT += 1
            if _SNAP_LINE_COUNT > 2 * keep:
                try:
                    with open(path, "r", encoding="utf-8") as fh:
                        lines = fh.readlines()
                    if len(lines) > 2 * keep:
                        with open(path, "w", encoding="utf-8") as fh:
                            fh.writelines(lines[-keep:])
                        _SNAP_LINE_COUNT = len(lines[-keep:])
                    else:
                        _SNAP_LINE_COUNT = len(lines)
                except OSError:
                    pass
        return sid
    except Exception:
        return None


def _check_auth(authorization: Optional[str], x_api_key: Optional[str]):
    key = CONFIG.get("api_key")
    if not key:
        return
    token = ""
    # 若直接以 Python 函数调用（未走 FastAPI 依赖注入），参数默认值可能为 Header 对象
    if authorization and isinstance(authorization, str) and authorization[:7].lower() == "bearer ":
        token = authorization[7:].strip()
    if not token and x_api_key and isinstance(x_api_key, str):
        token = x_api_key
    if not hmac.compare_digest(token.encode("utf-8"), str(key).encode("utf-8")):
        raise HTTPException(status_code=401, detail={"error": {"message": "invalid api key", "type": "auth_error"}})


def _cred() -> CredentialManager:
    if CONFIG["cred"] is None:
        raise HTTPException(status_code=503, detail={"error": {"message": "未找到登录凭据，请先在桌面端登录 CodeBuddy/WorkBuddy", "type": "auth_error"}})
    return CONFIG["cred"]


@app.get("/health")
def health():
    # 安全收窄：/health 无需鉴权即可访问，只暴露布尔/状态字段，
    # 不再返回 uid/nickname/enterpriseName/token 过期时间/auth 文件路径等敏感信息。
    # 身份信息请通过鉴权后的 /v1/* 接口或桌面控制台获取。
    cred = CONFIG["cred"]
    authenticated = False
    if cred is not None:
        try:
            cred.summary()
            authenticated = True
        except Exception:
            authenticated = False
    return {"status": "ok", "authenticated": authenticated}


# ---------------------------------------------------------------------------
# 积分数据源端点（GET /api/usage_summary —— Hermes token-stats 配额看板数据源）
# 返回结构与桌面端 Rust UsageSummary 完全对齐（uid/nickname/total/remain/used/
# is_paid_user/packages）；任何失败一律返回 {"error": "..."}，由调用方优雅降级。
# ---------------------------------------------------------------------------

# 计费域按账号区域切换（见 _backend_for_auth）：国内 copilot.tencent.com、国际 www.workbuddy.ai。
# 路径常量保持单一定义，避免新增同路径硬编码。
BILLING_SUMMARY_PATH = "/billing/meter/get-user-resource-summary"

# 测试注入点：pytest 通过 monkeypatch 注入 httpx.MockTransport；生产恒为 None
_BILLING_TRANSPORT_OVERRIDE = None


def _parse_usage_payload(data: dict) -> dict:
    """解析腾讯计费响应的 data 字段，聚合口径与桌面端 Rust usage_query 完全一致。

    容量为字符串（如 "1000.5"）转 float；缺失/非法按 0.0 计（比 Rust 的仅字符串
    解析更宽容的数字类型超集，对真实字符串载荷行为一致）。
    """
    total = remain = used = 0.0
    packages = []

    def _cap(entry: dict, key: str) -> float:
        v = entry.get(key)
        try:
            return float(v)
        except (TypeError, ValueError):
            return 0.0

    for p in data.get("Packages") or []:
        if not isinstance(p, dict):
            continue
        pt, pr, pu = (_cap(p, "CycleTotalCapacity"),
                      _cap(p, "CycleRemainCapacity"),
                      _cap(p, "CycleUsedCapacity"))
        total += pt
        remain += pr
        used += pu
        packages.append({
            "code": p.get("PackageCode") or "",
            "total": pt,
            "remain": pr,
            "used": pu,
            "unit": p.get("CapacityUnit") or "credits",
        })
    return {
        "total": total,
        "remain": remain,
        "used": used,
        "is_paid_user": bool(data.get("IsPaidUser")),
        "packages": packages,
    }


async def _fetch_billing_usage(access_token: str, uid: str, *, auth: dict | None = None,
                               transport=None) -> dict:
    """服务端直查腾讯计费接口；返回 UsageSummary 对齐 dict（不含身份字段）或 {"error": ...}。

    计费域按账号区域切换：国内 copilot.tencent.com、国际 www.workbuddy.ai。
    """
    headers = {
        "Authorization": f"Bearer {access_token}",
        "X-User-Id": uid,
        "Content-Type": "application/json",
        "User-Agent": _get_user_agent((auth or {}).get("domain")),
    }
    use_transport = transport or _BILLING_TRANSPORT_OVERRIDE
    try:
        client_kwargs = {"timeout": 15}
        if use_transport is not None:
            client_kwargs["transport"] = use_transport
        async with httpx.AsyncClient(**client_kwargs) as c:
            r = await c.post(f"{_backend_for_auth(auth)}{BILLING_SUMMARY_PATH}", headers=headers, json={})
    except httpx.HTTPError as e:
        return {"error": f"计费接口网络失败: {e}"}
    if r.status_code == 401:
        return {"error": "计费接口 HTTP 401（账号授权已失效，请刷新 Token 或重新网页授权登录）"}
    if r.status_code != 200:
        return {"error": f"计费接口 HTTP {r.status_code}"}
    try:
        body = r.json()
    except Exception:
        return {"error": "计费接口响应非 JSON"}
    if body.get("code") != 0:
        msg = body.get("msg") or body
        return {"error": f"积分查询失败: {msg}"}
    data = body.get("data")
    if not isinstance(data, dict):
        return {"error": "积分响应缺少 data 字段"}
    return _parse_usage_payload(data)


@app.get("/api/usage_summary")
async def api_usage_summary(
    authorization: Optional[str] = Header(default=None),
    x_api_key: Optional[str] = Header(default=None, alias="X-Api-Key"),
):
    """当前活跃账号的积分概览（Hermes token-stats 插件对接此端点）。"""
    _check_auth(authorization, x_api_key)

    token = ""
    uid = ""
    nickname = ""
    auth: dict = {}

    cred = CONFIG.get("cred")
    if cred is not None:
        try:
            session = cred.get_active_session()
            auth = session.get("auth") or {}
            account = session.get("account") or {}
            token = auth.get("accessToken") or ""
            uid = account.get("uid") or ""
            nickname = account.get("nickname") or ""
        except Exception as e:
            return {"error": f"读取活跃凭据失败: {e}"}

    if not token:
        try:
            path = _accounts_file()
            if not path.is_file():
                return {"error": f"accounts.json 不存在: {path}"}
            cfg = json.loads(path.read_text(encoding="utf-8-sig"))
            uid, session = _load_active_session(cfg)
        except json.JSONDecodeError as e:
            return {"error": f"accounts.json 解析失败: {e}"}
        except (OSError, ValueError) as e:
            return {"error": f"读取活跃账号失败: {e}"}

        auth = session.get("auth") or {}
        account = session.get("account") or {}
        token = auth.get("accessToken")
        if not token:
            return {"error": "活跃账号缺少 accessToken（请在桌面控制台重新授权或刷新 Token）"}
        nickname = account.get("nickname") or ""

    summary = await _fetch_billing_usage(token, uid, auth=auth)
    if "error" in summary:
        return summary
    # token 过期时腾讯侧会以 code!=0/HTTP 401 返回，已归一为上面的 error 路径
    return {"uid": uid, "nickname": nickname, **summary}


# ---------------------------------------------------------------------------
# 频率限制自曝端点（GET /api/rate_limit —— 上游 code 6004 冷却状态与滚动用量）
# ---------------------------------------------------------------------------

# 上游频率限制状态（仅记录真实发生的 6004 报文，不做任何推测）：
#   {model: {"code":6004, "message":…, "resetAtMs":…, "firstSeenMs":…, "lastSeenMs":…}}
_RATE_LIMIT_STATE: dict[str, dict] = {}
_ACCOUNT_COOLDOWNS: dict[tuple[str, str], dict] = {}
# model 名客户端可控，两个清单都必须有界（淘汰策略同 _FALLBACK_CAP）
_RATE_LIMIT_CAP = 64
_ACCOUNT_COOLDOWN_CAP = 256
_RATE_LIMIT_LOCK = threading.Lock()

# ---------------------------------------------------------------------------
# 11140 风控连坐状态机（2026-11-07 吸收 misakano7545 b494426a；
# 2026-11-20 吸收 de24d38f/d3edea90 的小步退避 + 阈值按池缩放 + 按域分桶）
#
# 上游把「账号存在异常行为，已被限制使用」判在**设备/出口**上，不是判在单个账号上。
# 本仓的既有处置是「命中 11140 就地返回、不换号」，这一层已经避免单个请求顺着轮转
# 扫全池；但连续的用户请求仍会一个个撞过去。因此再加一道全池暂停。
#
# 上游 340 号池的真实事故：固定「2 个号 → 全池停 30 分钟」造成连续停派、4,036 条
# 请求 503；且单一全局闸让 CN 扫荡把 global 账号一起停掉。现语义：
#   - 阈值 = max(2, 本域健康号 // 10)：号越多，越要多个号同时被限制才判定扫荡；
#   - 首次暂停 30s，连续触发 2 倍退避至 600s；平静 30 分钟清零 streak；
#   - 状态按 realm（cn/global）分桶，只有**所有**域都被暂停时才落下全池闸，
#     CN 扫荡不再连坐 global 账号；
#   - 同一 uid 重复命中只更新时间、不增加计数（否则一个号反复重试就能骗出暂停）；
#   - 进程内状态、重启清零——「暂停」是「现在先别打」，重启后重新判定即可。
# ---------------------------------------------------------------------------
_RESTRICTION_WINDOW_SEC = 900.0
# 账号级冷却时长（uid+model）：命中账号风控后 30 分钟内不再选它。
# ⚠️ 与下面的全池暂停常量语义分离，禁止合并或挪作他用。
_RESTRICTION_HOLD_SEC = 1800.0
_RESTRICTION_MIN_ACCOUNTS = 2
# 全池/单域暂停：首次 30s，连续触发 2 倍退避至 600s，平静 30 分钟清零 streak。
_RESTRICTION_PAUSE_BASE_SEC = 30.0
_RESTRICTION_PAUSE_MAX_SEC = 600.0
_RESTRICTION_CALM_RESET_SEC = 1800.0
_RESTRICTION_LOCK = threading.Lock()
# realm -> {"hits": {uid: ts}, "hold_until": monotonic, "streak": int, "last_trigger": monotonic}
_RESTRICTION_BUCKETS: dict[str, dict] = {}
_RESTRICTION_HOLD_UNTIL = 0.0


def _restriction_realm_key(realm) -> str:
    """realm 归一：global/intl → "global"，其余（含未知）→ "cn"（与出站兜底一致）。"""
    text = str(realm or "").strip().lower()
    return "global" if text in ("global", "intl", "international") else "cn"


def _restriction_threshold(realm_pool_size=None) -> int:
    """本域触发阈值 = max(2, 本域健康号数 // 10)。

    池规模未知/非法时退化为最小值 2（保持「至少两个不同账号」的语义）。
    """
    try:
        size = int(realm_pool_size or 0)
    except (TypeError, ValueError):
        size = 0
    return max(_RESTRICTION_MIN_ACCOUNTS, size // 10)


def _note_account_restriction(uid: str, realm: str = "", *,
                              realm_pool_size=None,
                              known_realms=None) -> float:
    """记一次账号级风控限制，返回本次触发的**本域**暂停秒数（0 = 未触发）。

    - realm: 该账号所属区域（cn/global）；空 = 未分区，等价旧行为（单域即全池）；
    - realm_pool_size: 本域健康号数，用于把阈值放大到 max(2, healthy // 10)；
    - known_realms: 当前账号池覆盖的区域。给全时，只有**所有**区域都在暂停中
      才落下全池闸（中间件据此 503）；单域暂停不影响其它区域。
    """
    global _RESTRICTION_HOLD_UNTIL
    if not uid:
        return 0.0
    now = time.monotonic()
    key = _restriction_realm_key(realm)
    with _RESTRICTION_LOCK:
        bucket = _RESTRICTION_BUCKETS.setdefault(
            key, {"hits": {}, "hold_until": 0.0, "streak": 0, "last_trigger": 0.0}
        )
        for u, ts in list(bucket["hits"].items()):
            if now - ts > _RESTRICTION_WINDOW_SEC:
                bucket["hits"].pop(u, None)
        bucket["hits"][uid] = now
        threshold = _restriction_threshold(realm_pool_size)
        if len(bucket["hits"]) < threshold:
            return 0.0
        if bucket["last_trigger"] and now - bucket["last_trigger"] >= _RESTRICTION_CALM_RESET_SEC:
            bucket["streak"] = 0
        pause = min(
            _RESTRICTION_PAUSE_MAX_SEC,
            _RESTRICTION_PAUSE_BASE_SEC * (2 ** min(int(bucket["streak"]), 8)),
        )
        bucket["hold_until"] = max(float(bucket["hold_until"]), now + pause)
        streak = int(bucket["streak"]) + 1
        bucket["streak"] = streak
        bucket["last_trigger"] = now
        bucket["hits"].clear()
        realms = sorted({_restriction_realm_key(r) for r in (known_realms or ())} | {key})
        if known_realms:
            holds = [_RESTRICTION_BUCKETS.get(r, {}).get("hold_until", 0.0) for r in realms]
            # 全池闸 = 所有已知域都在暂停时才落下；时长取「最早解除」的那个域，
            # 因为只要有任一域恢复可派发，就不该继续 503。
            _RESTRICTION_HOLD_UNTIL = min(holds) if all(h > now for h in holds) else 0.0
        else:
            _RESTRICTION_HOLD_UNTIL = max(_RESTRICTION_HOLD_UNTIL, float(bucket["hold_until"]))
    _log(
        f"⚠️ [风控连坐] {_RESTRICTION_WINDOW_SEC / 60:.0f} 分钟内 {key} 域 ≥{threshold} 个账号"
        f"被上游限制，本域暂停派发 {pause:.0f}s"
        f"（streak={streak}，期间不换号、不重试）"
    )
    return pause


def _restriction_pause_remaining(realm: str = "") -> float:
    """指定域的全池暂停剩余秒数（0 = 该域未暂停）。"""
    key = _restriction_realm_key(realm)
    with _RESTRICTION_LOCK:
        until = float(_RESTRICTION_BUCKETS.get(key, {}).get("hold_until", 0.0))
        remain = until - time.monotonic()
    return max(0.0, remain)


def _restriction_scope_for_accounts(accounts, uid: str, model: str = "") -> tuple[str, int, tuple[str, ...]]:
    """从账号池推导「该 uid 的区域 / 本域健康号数 / 池内所有区域」。

    realm 判定复用 `_backend_for_auth`（realm 优先、domain 回退），与出站路由同源，
    避免「路由走 global、风控却记到 cn」的分裂。健康 = 未处于该模型账号级冷却；
    当前 uid 通常刚落冷却，因此天然被排除 —— 这正是「还有多少个号能替它去探」。
    """
    counts = {"cn": 0, "global": 0}
    known: set[str] = set()
    found = None
    for u, session in accounts or []:
        session_auth = session.get("auth") if isinstance(session, dict) else None
        r = "global" if _backend_for_auth(session_auth) == BACKEND_INTL else "cn"
        known.add(r)
        if u == uid:
            found = r
        if model and _is_account_cooldown(u, model):
            continue
        counts[r] += 1
    realm = found or "cn"
    return realm, counts.get(realm, 0), tuple(sorted(known))


def _restriction_hold_remaining() -> float:
    """全池暂停剩余秒数（0 = 未暂停，可正常派发）。"""
    with _RESTRICTION_LOCK:
        remain = _RESTRICTION_HOLD_UNTIL - time.monotonic()
    return max(0.0, remain)


def _reset_restriction_state() -> None:
    """清空连坐状态（测试与将来「一键解冻」用）。"""
    global _RESTRICTION_HOLD_UNTIL
    with _RESTRICTION_LOCK:
        _RESTRICTION_BUCKETS.clear()
        _RESTRICTION_HOLD_UNTIL = 0.0


def _record_account_restriction(uid: str, model: str, err_text: str,
                                hold_sec: float | None = None) -> None:
    """账号被上游风控限制：写账号级冷却（按 uid+model），避免同一模型反复撞同一号。

    只写 `_ACCOUNT_COOLDOWNS`，不写 `_RATE_LIMIT_STATE[model]`——后者是模型级观测面，
    写入会让面板把「某账号被限制」误显示成「整个模型都在冷却」。
    """
    if not uid:
        return
    hold = float(hold_sec if hold_sec is not None else _RESTRICTION_HOLD_SEC)
    now_ms = int(time.time() * 1000)
    mono_now = time.monotonic()
    reset_ms = now_ms + int(hold * 1000)
    reset_local = time.strftime("%H:%M:%S", time.localtime(reset_ms / 1000))
    entry = {
        "code": 11140,
        "kind": "account_restricted",
        "message": (err_text or "")[:300],
        "resetAtMs": reset_ms,
        "resetLocal": reset_local,
        "monotonic_until": mono_now + hold,
        "firstSeenMs": now_ms,
        "lastSeenMs": now_ms,
        "uid": uid,
        "nickname": "",
    }
    with _RATE_LIMIT_LOCK:
        if ((uid, model) not in _ACCOUNT_COOLDOWNS
                and len(_ACCOUNT_COOLDOWNS) >= _ACCOUNT_COOLDOWN_CAP):
            oldest = min(_ACCOUNT_COOLDOWNS,
                         key=lambda k: _ACCOUNT_COOLDOWNS[k].get("lastSeenMs", 0))
            _ACCOUNT_COOLDOWNS.pop(oldest, None)
        old = _ACCOUNT_COOLDOWNS.get((uid, model))
        if isinstance(old, dict):
            if isinstance(old.get("resetAtMs"), (int, float)) and old["resetAtMs"] > entry["resetAtMs"]:
                entry["resetAtMs"] = int(old["resetAtMs"])
                entry["resetLocal"] = old.get("resetLocal", entry["resetLocal"])
            if isinstance(old.get("monotonic_until"), (int, float)) and old["monotonic_until"] > entry["monotonic_until"]:
                entry["monotonic_until"] = float(old["monotonic_until"])
            entry["firstSeenMs"] = old.get("firstSeenMs", entry["firstSeenMs"])
        _ACCOUNT_COOLDOWNS[(uid, model)] = entry


# 上游重置墙钟报文（限流与每日额度都会下发精确时刻）：
#   {"code":6004,"msg":"您的使用量已超出频率限制，将在 2026-09-08 22:11:33 UTC+8 重置，…"}
#   {"code":6008,"msg":"…将在 <t> UTC+8 重置…"}
# ⚠️ 不再把 `"code":6004` 写进正则：reset 的提取必须与「哪个码」解耦，否则 6008 等
#   同族码的 reset 会被漏掉（本机 94 条 6004 样本的 reset 中位 3.67h、最大 18.63h，
#   漏掉就退化成 2h 兜底 → 反复二次撞墙）。
_RATE_LIMIT_REST_RE = re.compile(
    r"将在\s*(\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2})\s*UTC\+8\s*重置"
)

# 兼容别名（既有调用方/测试引用的旧名）
_RATE_LIMIT_RE = _RATE_LIMIT_REST_RE


def _is_account_cooldown(uid: str, model: str) -> bool:
    if not uid:
        return False
    mono_now = time.monotonic()
    now_ms = time.time() * 1000
    with _RATE_LIMIT_LOCK:
        entry = _ACCOUNT_COOLDOWNS.get((uid, model))
        if not entry:
            return False
        mono_until = entry.get("monotonic_until")
        if mono_until is not None:
            if mono_now >= mono_until:
                _ACCOUNT_COOLDOWNS.pop((uid, model), None)
                return False
            return True
        if entry.get("resetAtMs", 0) <= now_ms:
            _ACCOUNT_COOLDOWNS.pop((uid, model), None)
            return False
        return True


def _get_account_nickname(uid: str) -> str:
    """根据 uid 查询对应账号的 nickname（若可查）。"""
    if not uid:
        return ""
    cred = CONFIG.get("cred")
    if not cred:
        return ""
    try:
        if hasattr(cred, "list_all_accounts"):
            for u, s in cred.list_all_accounts():
                if u == uid and isinstance(s, dict):
                    nick = (s.get("account") or {}).get("nickname")
                    if nick:
                        return str(nick)
        if hasattr(cred, "get_active_session"):
            s = cred.get_active_session()
            if isinstance(s, dict) and (s.get("account") or {}).get("uid") == uid:
                nick = (s.get("account") or {}).get("nickname")
                if nick:
                    return str(nick)
    except Exception:
        pass
    return ""


def _is_unauthorized_model_error(status_code: int, err_text: str) -> bool:
    if status_code != 400:
        return False
    t = err_text or ""
    return ("11102" in t) and (
        ("only available for authorized users" in t)
        or ("service info not found" in t)
    )


def _classify_11140(status_code: int, err_text: str) -> str:
    """把上游 11140 按「文案形态」分成三类（2026-11-07 吸收 misakano7545 b494426a）。

    同一个 code 11140 承载三种完全不同的语义，混为一谈会两头出错：

      - ``content``：内容审核拒绝（「内容未通过安全审核」/ 无文案）。属用户输入问题，
        不换号、不冷却、不重试（既有行为，保持不变）。
      - ``account_restricted``：账号风控文书（「账号存在异常行为，已被限制使用」/
        ``unusual activity``）。上游判据在**设备/出口**上，换号只会把下一个号也送进去
        （社区实测一次任务 7 个号全封）。命中就地停手 + 写账号冷却 + 喂全池暂停状态机。
      - ``model_rate``：同一 code 承载的模型级限流（``The model provider is
        rate-limiting requests.``）。它是可自愈的软限流，必须走限流分支而不是被当成
        内容审核（旧实现只看 code，会把它判成确定性拒绝，既不重试也不冷却）。

    ⚠️ 判据纪律：``account_restricted`` / ``model_rate`` 都要求 **code + 文案双条件**——
    只按 code 判会把 11140 的模型限流误判成账号终态；只按文案判会让正文里恰好讨论
    这些词的请求被误伤。``request illegal`` 仍归 ``content``：本仓历史实测它是内容
    审核形态，下游把它归账号受限属于另一条抓包口径，不据此改写本仓既有语义。
    """
    t = (err_text or "").strip()
    if not t:
        return ""
    try:
        data = json.loads(t)
    except Exception:
        data = None
    if isinstance(data, dict):
        auth_code = _authoritative_code(data)
        if auth_code is not None:
            if auth_code != "11140":
                return ""  # 顶层已是别的确定码（50001/6004/11102 等），不按 11140 处理
        elif not _find_code_anywhere(data, {"11140"}):
            msg = _semantic_text(data)
            if ("内容未通过安全审核" in msg) or ("未通过安全审核" in msg) or ("request illegal" in msg.lower()):
                return "content"
            return ""
        msg = _semantic_text(data)
    else:
        if ("内容未通过安全审核" in t) or ("未通过安全审核" in t) or ("request illegal" in t.lower()):
            return "content"
        if "11140" not in t:
            return ""
        msg = t
    low = msg.lower()
    if any(m in msg for m in ("账号存在异常行为", "已被限制")) or ("unusual activity" in low):
        return "account_restricted"
    if ("rate-limiting" in low) or ("rate limiting" in low):
        return "model_rate"
    return "content"


def _is_account_restriction(status_code: int, err_text: str) -> bool:
    """上游是否明确判「账号被风控限制」（11140 + 限制文书，双条件）。"""
    return _classify_11140(status_code, err_text) == "account_restricted"


def _is_content_policy_violation(status_code: int, err_text: str) -> bool:
    """上游 11140 内容审核拒绝（"内容未通过安全审核，请调整后重试" / request illegal）。

    此类错误为用户侧输入命中上游安全策略，与账号额度/网络无关。
    严禁触发切号重试（换号重试同样被拦且增加账号风险），严禁计入账号冷却。

    11140 的另外两种形态（账号风控 / 模型限流）由 `_classify_11140` 分流，
    不再走本函数——旧实现只按 code 判定，会把模型限流也当成确定性拒绝。
    """
    return _classify_11140(status_code, err_text) == "content"


# ---------------------------------------------------------------------------
# 空拒答（blank refusal）：上游安全策略抽样误伤的空转拒答
#
# 实测样本（2026-09-20，converter.log 与 usage/snapshots.jsonl 双重留痕）：
#   HTTP 200 + finish_reason=content_filter + tokens=0，
#   正文只有一句拒答文案（实测 "Sorry, I can't respond to this question."）。
#
# ⚠️ 两个必须记住的实测事实（否则修复会静默失效）：
#   ① **拒答文案确实在 content 里**（快照 resp 字段原文可证），
#      所以判据用的是「正文长度上限」，绝不能用「not content」——后者永远不成立。
#   ② 上游拼写是**下划线** ``content_filter``，而旧代码只比对连字符
#      ``content-filter``，导致真实命中从未被识别；同时旧的字节扫描把模型正文里
#      出现的「敏感/审核」字样当成命中，实测 7 次全是假阳性（均为成功响应）。
#      ⇒ 必须归一化拼写 + 结构化判定。
# ---------------------------------------------------------------------------

_FINISH_CONTENT_FILTER = "content_filter"

# 观察窗阈值：拒答文案实测 38 字符，留足余量；真实回答会迅速越过该线。
_BLANK_REFUSAL_MAX_CHARS = 200

# 上限 1 次重试（共 2 次尝试）。实测命中率 0.24% → 重试后约 0.0006%。
_BLANK_REFUSAL_MAX_RETRIES = 1


def _normalize_finish_reason(value) -> str:
    """归一化 finish_reason 拼写：去空白 + 小写 + 连字符转下划线。

    上游实测下发 ``content_filter``（下划线），而历史代码按 ``content-filter``
    （连字符）比对——两种拼写必须视为等价，否则真实拦截永远不会被识别。
    """
    if value is None:
        return ""
    return str(value).strip().lower().replace("-", "_")


def _is_blank_refusal(result) -> bool:
    """判定「空拒答」：抽样误伤的空转拒答，而非有实质产出的正常 content_filter。

    四项全中才算（任何一项不满足都不重试）：
    ① finish_reason 归一化后 == content_filter；
    ② 无 tool_calls；
    ③ usage 明确为 0 token（缺失证据一律 Fail-Closed 判否）；
    ④ 正文长度 ≤ _BLANK_REFUSAL_MAX_CHARS（拒答文案很短；长正文是有内容的正常语义）。
    """
    if not isinstance(result, dict):
        return False
    choices = result.get("choices")
    if not isinstance(choices, list) or not choices or not isinstance(choices[0], dict):
        return False
    choice = choices[0]
    if _normalize_finish_reason(choice.get("finish_reason")) != _FINISH_CONTENT_FILTER:
        return False
    msg = choice.get("message")
    if not isinstance(msg, dict):
        return False
    if msg.get("tool_calls"):
        return False

    usage = result.get("usage")
    if not isinstance(usage, dict):
        return False
    total = _usage_int(usage.get("total_tokens"))
    if total is None:
        prompt_t = _usage_int(usage.get("prompt_tokens"))
        completion_t = _usage_int(usage.get("completion_tokens"))
        if prompt_t is None and completion_t is None:
            return False  # 无 token 证据 → 不重试（Fail-Closed）
        total = (prompt_t or 0) + (completion_t or 0)
    if total != 0:
        return False
    # usage 内部一致性（外部评审 P1 采纳）：total_tokens==0 但明细非零属自相矛盾的报文
    # （如 total=0 / prompt=100），说明「零 token」这个证据本身不可信 → Fail-Closed 判否。
    # 任何一项明细非零都不得重试，否则会把有实质产出的响应再发一次。
    if any(_usage_int(v) for v in (
        usage.get("prompt_tokens"),
        usage.get("completion_tokens"),
        usage.get("input_tokens"),
        usage.get("output_tokens"),
    )):
        return False
    for detail_key in ("completion_tokens_details", "prompt_tokens_details"):
        detail = usage.get(detail_key)
        if isinstance(detail, dict) and _usage_int(detail.get("reasoning_tokens")):
            return False

    text = msg.get("content")
    if isinstance(text, list):  # 多模态 content 数组：只拼文本块
        text = "".join(b.get("text") or "" for b in text if isinstance(b, dict))
    if text and len(str(text)) > _BLANK_REFUSAL_MAX_CHARS:
        return False
    return True


# ---------------------------------------------------------------------------
# 降级事件观测（内存环形记录，随内核重启清零；/api/rate_limit 暴露给消费端）
# ---------------------------------------------------------------------------

_FALLBACK_EVENTS: dict[str, dict] = {}  # requested_model -> {actual, reason, count, firstMs, lastMs}
_FALLBACK_CAP = 16
_FALLBACK_LOCK = threading.Lock()


def _record_fallback_event(requested: str, actual: str, reason: str) -> None:
    """记录一次静默降级（requested→actual），同模型聚合计数，换目标时重置。"""
    if not requested or not actual or requested == actual:
        return
    now_ms = int(time.time() * 1000)
    with _FALLBACK_LOCK:
        prev = _FALLBACK_EVENTS.get(requested)
        if prev and prev.get("actual") == actual:
            prev["count"] = prev.get("count", 0) + 1
            prev["lastMs"] = now_ms
        else:
            if len(_FALLBACK_EVENTS) >= _FALLBACK_CAP and prev is None:
                # 淘汰最旧一条，防止清单无限增长
                oldest = min(_FALLBACK_EVENTS, key=lambda k: _FALLBACK_EVENTS[k].get("lastMs", 0))
                _FALLBACK_EVENTS.pop(oldest, None)
            _FALLBACK_EVENTS[requested] = {
                "actual": actual,
                "reason": reason or "unknown",
                "count": 1,
                "firstMs": now_ms,
                "lastMs": now_ms,
            }


def _upstream_error_code(err_text: str):
    """从上游错误体里提取结构化业务 code（保持 JSON 里的原始类型；缺失时返回 None）。

    用于屏蔽「requestId 等 hex 片段里恰好含 429/6004」造成的裸子串误判
    （实测 requestId 形如 `4290-6004-…` 会命中）。

    ⚠️ **不做类型强转**：`{"code":6004}` 返回 int 6004，`{"code":"6004"}` 返回 str "6004"。
    既有契约（test_fast_mode_and_gpt_fallback）与 /api/rate_limit 消费端都按原类型比较，
    强转字符串会让 `state["code"] == 6004` 这类断言与前端取值全部失效。需要按码族比较时
    由调用方显式 `str()`。

    取值优先级：
      ① 顶层 `code`（权威，非 0）→ 直接采用；
      ② 顶层无码时下钻 —— 覆盖实测的嵌套信封形态 `{"error":{"data":{"code":14018}}}`。
        旧实现只看 `error.code`，漏掉 `error.data.code`，于是 14017 这类嵌套码取不到，
        冷却台账里被写成兜底码（观测面与真实故障不符）。
    """
    if not err_text:
        return None
    try:
        data = json.loads(err_text)
    except Exception:
        return None
    if not isinstance(data, dict):
        return None
    code = data.get("code")
    if code is not None and str(code).strip() not in ("", "0"):
        return code
    found: list = []

    def _scan(obj, depth: int = 0) -> None:
        if depth > 4 or len(found) > 0:
            return
        if isinstance(obj, dict):
            c = obj.get("code")
            if c is not None and str(c).strip() not in ("", "0"):
                found.append(c)
                return
            for v in obj.values():
                if isinstance(v, (dict, list)):
                    _scan(v, depth + 1)
        elif isinstance(obj, list):
            for v in obj[:20]:
                if isinstance(v, (dict, list)):
                    _scan(v, depth + 1)

    _scan(data)
    return found[0] if found else None


def _authoritative_code(data) -> str | None:
    """取顶层业务码（权威源）。返回字符串；无可判定的权威码时返回 None。

    ⚠️ 这条区分是本模块的关键：上游有两种信封形态——
      ① 业务码在顶层：``{"code":11102,"msg":...,"details":{"code":6004,...}}``
         → **顶层码权威**，嵌套的同名字段只是元数据，下钻会制造假冷却
         （既有契约 `test_rate_limit_regex_must_not_bypass_signal_gate` 锁定）；
      ② 业务码在嵌套：``{"error":{"data":{"code":14018,...}}}``（实测额度耗尽形态）
         → 顶层无码，必须下钻才能识别。
    「权威」的判定口径（协同复核自查补出的洞）：顶层码必须是**非零数字**才算权威。
    `code:0`（成功信封）、`code:"unknown"`、`code:""`、缺失一律返回 None —— 早期实现把任何
    非空非零值都当权威，于是 ``429 + {"code":"unknown","msg":"rate limit"}`` 会被未知码
    一票否决而**漏判限流**（实测复现）。非数字码是「未定义占位」而非确定性业务结论，
    此时应放行给 msg 语义与状态码兜底。
    """
    if not isinstance(data, dict):
        return None
    code = data.get("code")
    if code is None:
        return None
    s = str(code).strip()
    if not s or s == "0":
        return None
    # 只认数字码为权威；非数字（unknown/占位）视为「无权威码」，放行给语义层
    if not s.lstrip("-").isdigit():
        return None
    return s


# 递归查找业务码的节点预算：畸形/超大报文不得让遍历开销失控。
_CODE_SEARCH_BUDGET = 200

# 非 SSE 探测缓冲上限（字符）：用于识别「HTTP 200 但正文不是 SSE」。仅在尚未见到任何
# `data:` 行时累积，见到即释放——所以正常流式路径不付额外内存代价。
_NON_SSE_PROBE_MAX_CHARS = 262144


def _find_code_anywhere(obj, wanted: set, _budget: list | None = None) -> bool:
    """在任意嵌套层级查找 `code` 字段是否命中 wanted（含嵌套信封）。

    上游会把业务码藏在嵌套信封里——实测额度耗尽码 14018 位于
    ``{"error":{"data":{"code":14018,...}}}``，只读顶层 `code` 必然漏判。
    遍历按节点预算裁剪，超出即停（Fail-Closed 返回未命中）。

    ⚠️ 调用方必须先用 `_authoritative_code` 判断顶层是否已有权威业务码；
    顶层有码时**不得**调用本函数（嵌套同名字段是元数据，不是判据）。
    """
    if _budget is None:
        _budget = [_CODE_SEARCH_BUDGET]
    if _budget[0] <= 0:
        return False
    if isinstance(obj, dict):
        _budget[0] -= 1
        code = obj.get("code")
        if code is not None and str(code) in wanted:
            return True
        for v in obj.values():
            if isinstance(v, (dict, list)) and _find_code_anywhere(v, wanted, _budget):
                return True
    elif isinstance(obj, list):
        for v in obj[:50]:
            if isinstance(v, (dict, list)) and _find_code_anywhere(v, wanted, _budget):
                return True
    return False


def _semantic_text(data: dict) -> str:
    """从结构化错误体里取出可用于语义判定的文案字段（绝不返回整串 JSON）。"""
    if not isinstance(data, dict):
        return ""
    parts = []
    for key in ("msg", "message", "displayMsg"):
        v = data.get(key)
        if isinstance(v, str):
            parts.append(v)
        elif isinstance(v, dict):
            for sub in ("zh", "zh-hant", "en"):
                if isinstance(v.get(sub), str):
                    parts.append(v[sub])
    err = data.get("error")
    if isinstance(err, dict):
        for key in ("msg", "message"):
            if isinstance(err.get(key), str) and not parts:
                parts.append(err[key])
    return " ".join(parts)


# ---------------------------------------------------------------------------
# 额度耗尽 / 每日额度 / 限流 的三层分类（协同复核后重构）
#
# 上游把「计费额度」与「频控限流」分在不同错码族，二者恢复语义完全不同；把它们塞进
# 同一个冷却分支会两头出错（把有余量的账号停到次日，或让空号 5 分钟后重新入池）。
#
# 本机实测依据（converter.log，12854 行）：
#   · 14018 = 用户额度已尽，**报文不带任何 reset 时间**（105/105 条均无）：
#       ✗ HTTP 429 | deepseek-v4.1-flash |
#         {"error":{"data":{"code":14018,"msg":"额度已用尽…购买加量包…"}}}
#   · 6004 = 模型级限流，**报文带精确 reset 墙钟**（94 条配对样本）：
#       ✗ {"code":6004,"msg":"您的使用量已超出频率限制，将在 2026-09-13 20:28:49 UTC+8 重置…"}
#       该 reset 距发生时刻中位 3.67h、最大 18.63h，**89.4%（84/94）超过 2h**。
#
# 上游 Sliverkiss/workbuddy2api（Go 版）的分类契约（其 client_test.go 逐条锁定）：
#   14017            → ErrAccountFault（试用未激活/账号态故障）→ 短冷却 + 换号，可自愈
#   14018            → ErrHardCredit （余额/额度耗尽）        → 长冷却等恢复
#   {200,code:1,"model usage limit exceeded"} → ErrSoftRate（模型频控，**不是**硬额度）
#   {200,"quota exceeded"}                    → ErrHardCredit
#
# 2026-11-07 按官方内置 CLI 的 classifyErrorDetail 码表扩族（来源：
# zx-yk/workbuddy2api-panel 304aa5e3，一手取自 codebuddy-lite-wb.mjs）：
#   [14001,14002,14012,14013,14014,14018,14019] → quota/quota_balance_exhausted
#   [14015]                                     → auth/auth_expired
#   [14016,14017]                               → quota/quota_not_activated
# 上游把这些错误全套在 HTTP 429 上返回；429 只说明「这次没成」，不说明原因。只按状态码
# 兜底会把额度耗尽当软限流（5 分钟后回来还是空）、把授权过期当软限流（冷却→恢复→再失败
# 的无限循环）。因此这几类必须「业务码优先于状态码」。
# 仍不动的：10105（活跃会话过多，可自愈，保持软限流）、6000-6008（模型级限流）、
# 14003（模型繁忙）、6020/6021（渠道容量）。
# ---------------------------------------------------------------------------

# ① 额度耗尽（硬额度）：官方 subcategory = quota_balance_exhausted。
#    14001 UsageLimitExceeded / 14002 同族变体 / 14012 企业版 / 14013 腾讯侧 /
#    14014 企业额度耗尽 / 14018 用户额度耗尽 / 14019 无 token 预算。
_CREDIT_EXHAUSTED_CODES = {"14001", "14002", "14012", "14013", "14014", "14018", "14019"}

# ② 账号态故障（可自愈）：14015 授权过期 / 14016 企业未激活 / 14017 试用未激活。
#    重登、补完 register 或开通流程后可能恢复，故**短冷却 + 换号**，绝不按额度耗尽
#    停到次日（那会让用户补完流程后仍然用不了）。
_ACCOUNT_FAULT_CODES = {"14015", "14016", "14017"}

# ③ 每日额度码（TPD/RPD）：恢复边界是**日**而非小时，冷却须对齐上游 reset 墙钟，
#    无 reset 时才退化为保守按日；不得与瞬时频控共用 2h 封顶。
_DAILY_QUOTA_CODES = {"6004", "6008"}

# ④ 瞬时模型请求速率限流（14003 RateLimitError / quota_request_limit）：
#    上游官方文案「当前模型请求繁忙，请切换模型或稍后重试」，属瞬时模型级抖动，
#    非日级额度亦非账号级故障，秒级短冷却（默认 20s±5s，上限 120s）。
_REQUEST_RATE_CODES = {"14003"}

_CREDIT_EXHAUSTED_MAX_SEC = 90000

# 限流冷却上界（秒）。不再是 2h：本机实测 6004/6008（每日额度 TPD/RPD）下发的 reset
# 距发生时刻中位 3.67h、最大 18.63h，**89.4%（84/94）超过 2h**。封顶 2h 会让账号在
# 额度未恢复时就重新入池 → 立刻二次撞墙（用户侧表现为「换了一圈又全撞限流」）。
# 取 24h+1h 余量，仍然有界（防上游下发荒谬的远期时刻把账号永久冻结）。
_RATE_LIMIT_MAX_SEC = 90000

# 账号态故障（14017 试用未激活）冷却时长：短冷却 + 换号即可，可自愈。
_ACCOUNT_FAULT_COOLDOWN_SEC = 300.0

# 每日额度（6004/6008）**无上游 reset** 时的兜底墙钟小时（UTC+8）。
# 与额度耗尽同取 00:00：日级额度不该在 5 分钟后重新入池（本机 94 条样本的 reset
# 距发生时刻中位 3.67h、89.4% 超过 2h），退化成软限流必然二次撞墙。
_DAILY_QUOTA_FALLBACK_HOUR = 0

# 额度耗尽兜底墙钟的小时（UTC+8，本仓本地时区口径）。
#
# ⚠️ 为什么不是 00:00，也不是上游的 04:00：
#   · 上游用 04:00，是因为它的**签到任务在 09:00/21:00 执行**，04:00 只是那之前的一个
#     任意墙钟（其 cooldown.go 注释即写明「等签到任务（09:00/21:00）恢复」）；
#   · 本仓签到手动手动触发、无自动任务（`/api/checkin/claim`，用户拍板 2026-09-08），
#     照抄 04:00 没有本仓依据；
#   · 本机实测 14018 报文**不含 reset 时间**（105/105），无法向「reset 优先」求解；
#   · 但 14018 恢复**早于**次日 00:00 从未在本机出现，而晚于也未被观察到，
#     故取「次日 00:00」——它是本仓唯一有依据的**日边界**（滚动日用量切分口径）。
#   真正稳妥的是上游下发 reset 时优先用它（见 `_extract_reset_ms`），此处仅兜底。
_CREDIT_EXHAUSTED_FALLBACK_HOUR = 0

_CREDIT_EXHAUSTED_PHRASES = (
    "额度已用尽", "额度不足", "余额不足", "积分不足", "加量包",
    "credits exhausted", "credit exhausted", "insufficient credit",
    "insufficient credits",
    # "quota exceeded" 保留：上游 client_test.go 明确把 {200,"quota exceeded"} 归 ErrHardCredit。
    "quota exceeded",
)

# 明确**排除**的措辞：上游把 "model usage limit exceeded" / "usage limit exceeded" /
# "rate limit" 归 ErrSoftRate（模型频控）。旧实现把它放进硬额度词表 → 有余量的账号
# 被判「额度耗尽」停到次日（上游测试恰以此为反例）。
_SOFT_RATE_PHRASES = (
    "usage limit exceeded", "model usage limit exceeded",
    "usage limit reached", "rate limit", "rate-limited", "too many requests",
)


def _extract_reset_ms(err_text: str) -> tuple[int, str] | None:
    """从上游报文里提取精确重置墙钟（`将在 <t> UTC+8 重置`）。无则 None。

    上游在限流/每日额度报文里会下发精确 reset 时间；能拿到时**必须优先采用**，
    这比任何本地兜底墙钟都准（本机 6004 样本中 reset 距发生时刻中位 3.67h、最大 18.63h）。
    """
    m = _RATE_LIMIT_REST_RE.search(err_text or "")
    if not m:
        return None
    try:
        ms = int(
            datetime.datetime.strptime(m.group(1), "%Y-%m-%d %H:%M:%S")
            .replace(tzinfo=datetime.timezone(datetime.timedelta(hours=8)))
            .timestamp() * 1000
        )
        return ms, m.group(1)[11:]
    except Exception:
        return None


def _is_credit_exhausted_signal(status_code: int | None, err_text: str) -> bool:
    """判定「额度/配额耗尽」（硬额度，恢复以日为单位）。

    口径（与 `_is_rate_limit_signal` 同源的纪律）：
      - 结构化报文：只看业务码（含嵌套 `error.data.code`）+ 语义字段文案，
        **绝不整串裸扫**；有码但不在码表内即判否（防误判）；
      - 软限流措辞（`usage limit exceeded` 等）**先排除**——上游把它归 ErrSoftRate；
      - 非 JSON 文本：要求整词短语；HTML 错误页直接判否；
      - 一律要求 status >= 400（正常回答正文里出现「额度」不得触发）。
    """
    if status_code is not None and status_code < 400:
        return False
    text = (err_text or "").strip()
    if not text:
        return False
    try:
        data = json.loads(text)
    except Exception:
        data = None
    if isinstance(data, dict):
        auth_code = _authoritative_code(data)
        if auth_code is not None:
            # 顶层业务码权威：命中额度码族即判是，否则判否（顶层已是别的确定性问题）
            return auth_code in _CREDIT_EXHAUSTED_CODES
        if _find_code_anywhere(data, _CREDIT_EXHAUSTED_CODES):
            return True
        msg = _semantic_text(data)
        if not msg:
            return False
        low = msg.lower()
        if any(p in low for p in _SOFT_RATE_PHRASES):
            return False  # 模型频控 ≠ 额度耗尽（上游 ErrSoftRate 契约）
        return any(p in msg or p in low for p in _CREDIT_EXHAUSTED_PHRASES)
    if data is not None:
        return False
    if text.lstrip().startswith("<"):
        return False  # HTML 错误页（网关/代理）不是业务报文
    low = text.lower()
    if any(p in low for p in _SOFT_RATE_PHRASES):
        return False
    return any(p in text or p in low for p in _CREDIT_EXHAUSTED_PHRASES)


def _is_account_fault_signal(status_code: int | None, err_text: str) -> bool:
    """判定「账号态故障」（14017：试用未激活 / 账号未完整开通）。

    与额度耗尽的区别（上游 client_test.go 锁定）：它是**账号状态**问题，短冷却 + 换号，
    账号完成开通后即可恢复；按额度耗尽停到次日是错的（会白丢一个本可用的账号窗口）。
    """
    if status_code is not None and status_code < 400:
        return False
    text = (err_text or "").strip()
    if not text:
        return False
    try:
        data = json.loads(text)
    except Exception:
        data = None
    if not isinstance(data, dict):
        return False
    auth_code = _authoritative_code(data)
    if auth_code is not None:
        return auth_code in _ACCOUNT_FAULT_CODES
    return _find_code_anywhere(data, _ACCOUNT_FAULT_CODES)


def _next_day_reset_ms(hour: int = 0) -> tuple[int, str]:
    """下一个「本地日边界」（UTC+8 的 hour:00）。兜底墙钟必须落在未来，否则顺延一天。

    本仓的日边界口径是 00:00（UTC+8，与滚动日用量切分一致），额度耗尽与每日额度共用。
    """
    tz8 = datetime.timezone(datetime.timedelta(hours=8))
    now = datetime.datetime.now(tz8)
    nxt = (now + datetime.timedelta(days=1)).replace(
        hour=hour, minute=0, second=0, microsecond=0)
    if nxt <= now:
        nxt += datetime.timedelta(days=1)
    return int(nxt.timestamp() * 1000), nxt.strftime("%Y-%m-%d %H:%M:%S")


def _credit_exhausted_reset(err_text: str = "") -> tuple[int, str]:
    """额度耗尽的长冷却终点：**优先上游 reset 墙钟，否则兜底次日 00:00（UTC+8）**。

    本机实测 14018 报文不含 reset 时间（105/105），所以兜底路径才是现网主路径；但一旦
    上游开始下发 reset，本函数会立刻改用它（不写死任何本地臆测时刻）。兜底取「次日
    00:00」的理由见 `_CREDIT_EXHAUSTED_FALLBACK_HOUR` 注释。
    """
    hit = _extract_reset_ms(err_text)
    if hit is not None:
        return hit
    return _next_day_reset_ms(_CREDIT_EXHAUSTED_FALLBACK_HOUR)


def _rate_limit_phrase_hit(text: str, allow_numeric: bool = True) -> bool:
    """限流语义短语命中判定（仅用于 msg/正文，不含请求元数据）。

    「频率过高」是上游真实下发过的措辞（实测 `{"code": 6004, "msg": "请求频率过高，请稍后再试"}`），
    与「频率限制 / 使用量超出」同属无歧义整词。

    英文侧覆盖上游 ErrSoftRate 的契约措辞（其 client_test.go 逐条锁定）：
    `rate limit` / `usage limit exceeded` / `model usage limit exceeded` /
    `usage limit reached` / `too many requests` —— 这些都是**模型频控**，
    必须能被限流判据认到，否则会落到「不换号、按普通 4xx 透传」的静默路径。

    ⚠️ `allow_numeric=False` 用于**非结构化的自由文本回退**：此时 `429` / `6004`
      裸子串会命中网关 HTML 错误页正文（实测 `<html>…502 Bad Gateway…upstream 429…`
      会被判成限流，把好账号打进 300s 假冷却）。结构化 JSON 路径不受影响。
    """
    low = (text or "").lower()
    if (
        ("频率限制" in text)
        or ("频率过高" in text)
        or ("使用量超出" in text)
        or ("请求过于频繁" in text)
        or ("请求频繁" in text)
        or ("模型请求繁忙" in text)
        or ("too many requests" in low)
        or ("rate limit" in low)
        or ("rate-limited" in low)
        or ("usage limit exceeded" in low)
        or ("usage limit reached" in low)
    ):
        return True
    if allow_numeric:
        return ("429" in text) or ("6004" in text)
    return False


# 上游限流码族（来自官方 bundle 逆向：6000 Craft / 6001 TPS / 6002 TPM / 6003 TPH /
# 6004 TPD / 6005 RPS / 6006 RPM / 6007 RPH / 6008 RPD，以及 14003 模型级瞬时频控）。
# 本仓现网实测到 6004 与 14003，扩族是为了「限流了却不换号」的同族缺陷：
# 400/200 信封里的限流码不能按普通 4xx 透传。
_RATE_LIMIT_CODES = {str(c) for c in range(6000, 6009)} | _REQUEST_RATE_CODES


def _is_rate_limit_signal(status_code: int | None, err_text: str) -> bool:
    """判定上游错误是否属于限流（6000-6008 码族 / 429）。

    **结构化报文只看语义字段**：裸子串匹配（`"429" in text`、`"6004" in text`）会命中
    requestId 这类 hex 片段（实测 `...4290-6004-abcd...`），把确定性错误误判成限流 →
    触发无谓切号与假冷却。规则：
      - JSON 报文有顶层 `code` → 只按该码判（权威），命中限流码族即限流，否则判否；
      - JSON 报文无顶层 `code` → 才允许下钻嵌套信封，再看 `msg` / `message` 语义字段
        （保留历史格式兼容），**绝不扫描整个序列化 JSON**；
      - 非 JSON 文本才回退宽松子串判据（且不再吃裸 `429`/`6004` 数字）。
    中文短语「频率限制 / 使用量超出」是无歧义整词，两种情形都保留。

    ⚠️ HTTP 429 **不能**直接判真：实测报文
    ``{"code":11102,"msg":"model unavailable","details":{"code":6004,...}}`` 就是
    429 下发、顶层码却是 11102（模型不可用）。旧的 `if status_code == 429: return True`
    在真值表里位于顶部，会抢在顶层码仲裁之前命中 → 把这个确定性错误判成限流，
    补出的「顶层码权威」在最重要的 429 场景反而失效。
    正确口径：429 是**传输层提示**，业务码给出时以业务码为准；只有当报文里没有任何
    可判定的业务码/语义时才用它兜底。
    """
    text = err_text or ""
    try:
        data = json.loads(text)
    except Exception:
        data = None
    if isinstance(data, dict):
        auth_code = _authoritative_code(data)
        if auth_code is not None:
            # 顶层业务码权威（含 HTTP 429 场景）：命中码族即限流，否则判否
            return auth_code in _RATE_LIMIT_CODES
        if _find_code_anywhere(data, _RATE_LIMIT_CODES):
            return True
        msg = data.get("msg") or data.get("message") or ""
        msg = msg if isinstance(msg, str) else str(msg)
        disp = data.get("displayMsg")
        if isinstance(disp, dict):
            disp_zh = disp.get("zh") or ""
            disp_en = disp.get("en") or ""
            msg = f"{msg} {disp_zh} {disp_en}".strip()
        elif isinstance(disp, str):
            msg = f"{msg} {disp}".strip()
        # 结构里既无业务码也无语义 → 才让状态码兜底
        return _rate_limit_phrase_hit(msg) or (status_code == 429 and not msg.strip())
    if status_code == 429:
        return True
    return _rate_limit_phrase_hit(text, allow_numeric=False)


def _record_rate_limit(model: str, err_text: str, uid: str | None = None, status_code: int | None = None) -> None:
    """从上游错误体里识别限流/每日额度/额度耗尽并记录重置时刻（幂等，同一 reset 只更新 last_seen）。

    ⚠️ 判定顺序：**先过分类门**（结构化报文以顶层语义字段为准），
    再让重置时间正则只负责提取精确重置时刻**。反过来的话，正则会在整串里命中
    嵌套 metadata 的 `code:6004 + 重置时间` 结构（如顶层 code=11102 的错误体携带
    details.code=6004），绕过语义门写入**假冷却**，让调度无端避让正常账号。

    三类语义与冷却（协同复核后分层，不再共用一条 2h 封顶）：
      ① 额度耗尽（14018）：恢复以日为单位 → 上游 reset 优先，否则兜底次日 00:00；
      ② 账号态故障（14017）：可自愈的账号状态问题 → **短冷却** + 换号（绝不按额度停到次日）；
      ③ 限流（6000-6008 码族 / 429）：**上游 reset 墙钟优先**；无 reset 才用 5min±45s
         抖动。6004/6008 属每日额度（TPD/RPD），本机实测 reset 中位 3.67h、最大 18.63h，
         89.4% 超过 2h —— 统一 2h 封顶会让账号解冻后立刻二次撞墙（这正是本批要修的病）。
    """
    credit_exhausted = _is_credit_exhausted_signal(status_code, err_text)
    account_fault = (not credit_exhausted) and _is_account_fault_signal(status_code, err_text)
    if not credit_exhausted and not account_fault and not _is_rate_limit_signal(status_code, err_text):
        return
    now_ms = int(time.time() * 1000)
    mono_now = time.monotonic()
    # 记录真实业务码（不再一律写 14018/6004 —— 旧实现会把 14017 记成 14018，
    # 让观测面与真实故障不符）
    real_code = _upstream_error_code(err_text)
    if not real_code:
        # 无结构化码：按已判定的语义给出可读兜底码（保持台账可诊断）
        real_code = 14018 if credit_exhausted else (14017 if account_fault else "")
    if credit_exhausted:
        # 额度耗尽：上游 reset 优先；无 reset 兜底次日 00:00
        reset_ms, reset_local = _credit_exhausted_reset(err_text)
        delta_sec = max(5.0, min(float(_CREDIT_EXHAUSTED_MAX_SEC),
                                 (reset_ms - now_ms) / 1000.0))
        kind = "credit_exhausted"
    elif account_fault:
        # 账号态故障：短冷却 + 换号（可自愈，账号完成开通后即可恢复）
        delta_sec = _ACCOUNT_FAULT_COOLDOWN_SEC + random.uniform(-45.0, 45.0)
        reset_ms = int((time.time() + delta_sec) * 1000)
        reset_local = time.strftime("%H:%M:%S", time.localtime(reset_ms / 1000))
        kind = "account_fault"
    else:
        hit = _extract_reset_ms(err_text)
        is_daily = str(real_code) in _DAILY_QUOTA_CODES if real_code else False
        is_req_rate = str(real_code) in _REQUEST_RATE_CODES if real_code else False
        if hit is not None:
            # 上游下发的精确重置墙钟优先（每日额度 reset 常远超 2h；瞬时频控封顶 120s）
            reset_ms, reset_local = hit
            max_sec = 120.0 if is_req_rate else float(_RATE_LIMIT_MAX_SEC)
            delta_sec = max(5.0, min(max_sec, (reset_ms - now_ms) / 1000.0))
        elif is_daily:
            # 每日额度（6004/6008）**无 reset 时不得退化成 5 分钟软限流**：它是日级额度，
            # 5 分钟后重新入池必然二次撞墙（本机 94 条样本的 reset 中位 3.67h）。
            # 按日边界保守兜底，与额度耗尽同口径。
            reset_ms, reset_local = _next_day_reset_ms(_DAILY_QUOTA_FALLBACK_HOUR)
            delta_sec = max(5.0, min(float(_RATE_LIMIT_MAX_SEC), (reset_ms - now_ms) / 1000.0))
        elif is_req_rate:
            # 瞬时模型请求速率限流（14003）：秒级短冷却（20s±5s），避免 300s 软限流导致整个模型被过度冷冻
            delta_sec = 20.0 + random.uniform(-5.0, 5.0)
            reset_ms = int((time.time() + delta_sec) * 1000)
            reset_local = time.strftime("%H:%M:%S", time.localtime(reset_ms / 1000))
        else:
            # 瞬时频控（6000-6003/6005-6007 或无码 429）：无精确时刻时注入 ±45s 去相关
            # 抖动（255s~345s），杜绝多协程同一毫秒二次惊群
            delta_sec = 300.0 + random.uniform(-45.0, 45.0)
            reset_ms = int((time.time() + delta_sec) * 1000)
            reset_local = time.strftime("%H:%M:%S", time.localtime(reset_ms / 1000))
        kind = "daily_quota" if is_daily else ("request_rate" if is_req_rate else "rate_limit")
    monotonic_until = mono_now + delta_sec
    with _RATE_LIMIT_LOCK:
        prev = _RATE_LIMIT_STATE.get(model)
        if prev is None and len(_RATE_LIMIT_STATE) >= _RATE_LIMIT_CAP:
            # 先清已过期的冷却痕迹，不够再淘汰最旧，保证清单有界
            for k in [k for k, e in _RATE_LIMIT_STATE.items()
                      if e.get("resetAtMs", 0) <= now_ms]:
                _RATE_LIMIT_STATE.pop(k, None)
            if len(_RATE_LIMIT_STATE) >= _RATE_LIMIT_CAP:
                oldest = min(_RATE_LIMIT_STATE,
                             key=lambda k: _RATE_LIMIT_STATE[k].get("lastSeenMs", 0))
                _RATE_LIMIT_STATE.pop(oldest, None)
        curr_uid = uid
        if not curr_uid and CONFIG.get("cred"):
            try:
                curr_uid = getattr(CONFIG["cred"], "get_active_uid", lambda: "")()
            except Exception:
                pass
        lim_nick = _get_account_nickname(curr_uid) if curr_uid else ""

        # ChatGPT 对拍 P1-2 落地：冷却单调最大化（effective_until = max(old, new)），
        # 针对同一 uid+model 的并发迟到观测，绝不能把已建立的更长冷却覆盖为更短时间。
        # 注意：多账号隔离，每个账号各自独立记录，不跨账号继承单调截止时间。
        old_state = _RATE_LIMIT_STATE.get(model)
        if old_state and isinstance(old_state, dict) and old_state.get("uid") == (curr_uid or ""):
            old_reset_ms = old_state.get("resetAtMs")
            if isinstance(old_reset_ms, (int, float)) and old_reset_ms > reset_ms:
                reset_ms = int(old_reset_ms)
                reset_local = old_state.get("resetLocal", reset_local)
            old_mono = old_state.get("monotonic_until")
            if isinstance(old_mono, (int, float)) and old_mono > monotonic_until:
                monotonic_until = float(old_mono)

        entry = {
            "code": real_code or (14018 if credit_exhausted else 6004),
            "kind": kind,
            "message": (err_text or "")[:300],
            "resetAtMs": reset_ms,
            "resetLocal": reset_local,
            "monotonic_until": monotonic_until,
            "firstSeenMs": prev["firstSeenMs"] if prev and prev.get("resetAtMs") == reset_ms else now_ms,
            "lastSeenMs": now_ms,
            "uid": curr_uid or "",
            "nickname": lim_nick,
        }
        _RATE_LIMIT_STATE[model] = entry

        if curr_uid:
            if ((curr_uid, model) not in _ACCOUNT_COOLDOWNS
                    and len(_ACCOUNT_COOLDOWNS) >= _ACCOUNT_COOLDOWN_CAP):
                oldest = min(_ACCOUNT_COOLDOWNS,
                             key=lambda k: _ACCOUNT_COOLDOWNS[k].get("lastSeenMs", 0))
                _ACCOUNT_COOLDOWNS.pop(oldest, None)
            
            # 单账号级冷却单调最大化
            old_acc_state = _ACCOUNT_COOLDOWNS.get((curr_uid, model))
            acc_entry = dict(entry)
            if old_acc_state and isinstance(old_acc_state, dict):
                old_acc_reset = old_acc_state.get("resetAtMs")
                if isinstance(old_acc_reset, (int, float)) and old_acc_reset > acc_entry["resetAtMs"]:
                    acc_entry["resetAtMs"] = int(old_acc_reset)
                    acc_entry["resetLocal"] = old_acc_state.get("resetLocal", acc_entry["resetLocal"])
                old_acc_mono = old_acc_state.get("monotonic_until")
                if isinstance(old_acc_mono, (int, float)) and old_acc_mono > acc_entry["monotonic_until"]:
                    acc_entry["monotonic_until"] = float(old_acc_mono)
            _ACCOUNT_COOLDOWNS[(curr_uid, model)] = acc_entry


def _parse_expiry_timestamp(v: Any) -> int:
    """解析资产到期时间，兼容 epoch 秒、毫秒与常见时间字符串（参考 momo0410/workbuddy-switch-gateway）。"""
    if v is None:
        return 0
    if isinstance(v, (int, float)):
        val = int(v)
        if val <= 0:
            return 0
        if val > 1_000_000_000_000:
            return val // 1000
        return val
    s = str(v).strip()
    if not s:
        return 0
    try:
        val = int(s)
        if val > 1_000_000_000_000:
            return val // 1000
        return val
    except ValueError:
        pass
    for fmt in ("%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S", "%Y-%m-%d"):
        try:
            dt = datetime.datetime.strptime(s.split(".")[0], fmt)
            return int(dt.timestamp())
        except Exception:
            continue
    return 0


_PROBE_INFLIGHT: set[tuple[str, str]] = set()
_PROBE_LOCK = threading.Lock()


def _is_probe_inflight(uid: str, model: str) -> bool:
    with _PROBE_LOCK:
        return (uid, model) in _PROBE_INFLIGHT


def _acquire_probe(uid: str, model: str) -> bool:
    with _PROBE_LOCK:
        if (uid, model) in _PROBE_INFLIGHT:
            return False
        _PROBE_INFLIGHT.add((uid, model))
        return True


def _release_probe(uid: str, model: str) -> None:
    with _PROBE_LOCK:
        _PROBE_INFLIGHT.discard((uid, model))


# 全池冷却（单飞探针在途）时给后来者的 Retry-After（秒）。
# 固定短值：账号没有故障，只是要等探针那一次上游往返的结果；不能按冷却剩余时间给
# （6004 冷却动辄几分钟，会让客户端白等）。取值对齐 misakano7545/workbuddy2api-panel b5f33e82
# 的 poolBusyRetryAfterSec（上游实测：把「忙」报成 503 让下游 3 小时重试 660 次 vs 网关只拒 38 次）。
_ALL_COOLDOWN_RETRY_AFTER_SEC = 5


def _all_cooldown_response(protocol: str, model_name: str) -> JSONResponse:
    """全池冷却（探针在途）的 429 + Retry-After 响应，按协议成形（openai / anthropic）。

    借鉴 misakano7545/workbuddy2api-panel `b5f33e82`（pool_busy）与 `4f4cd0bf` 的 429 出口：
    把「忙 / 冷却」报成 503「服务不可用」，标准客户端会按服务端故障重试，重试又把探针窗口
    压满，正反馈。429 是标准的「过载，稍后重试」语义，客户端会照 Retry-After 退避。
    必须用 JSONResponse 而不是 HTTPException(detail=...)：后者会被 FastAPI 包成
    {"detail": {"error": ...}}，OpenAI SDK 读不到 error 字段。
    与 11140 连坐暂停的 503（`RestrictionHoldMiddleware`，「停手、别重试」）语义不同，不得合并。
    """
    message = f"模型 {model_name} 所有账号均处于冷却中，正在执行单飞探测自愈，请稍后重试"
    headers = {"Retry-After": str(_ALL_COOLDOWN_RETRY_AFTER_SEC)}
    if protocol == "anthropic":
        content = {"type": "error", "error": {"type": "rate_limit_error", "message": message}}
    else:
        content = {"error": {"message": message, "type": "rate_limit_error", "code": "all_accounts_cooldown"}}
    return JSONResponse(status_code=429, content=content, headers=headers)


def _clear_account_cooldown(uid: str, model: str, req_start_ms: float | None = None) -> None:
    with _RATE_LIMIT_LOCK:
        entry = _ACCOUNT_COOLDOWNS.get((uid, model))
        if not entry:
            return
        # 外部架构复核 P1：并发防反转——若限流发生于当前请求开始之后，禁止迟到成功覆盖新冷却
        if req_start_ms is not None:
            cooldown_created_at = entry.get("lastSeenMs", 0)
            if cooldown_created_at > req_start_ms:
                return
        _ACCOUNT_COOLDOWNS.pop((uid, model), None)


def _get_cooldown_reset_ms(uid: str, model: str) -> float:
    with _RATE_LIMIT_LOCK:
        entry = _ACCOUNT_COOLDOWNS.get((uid, model))
        if entry:
            mono_until = entry.get("monotonic_until")
            if mono_until is not None:
                return float(mono_until)
            return float(entry.get("resetAtMs", 0.0))
    return 0.0


class AccountRotator:
    """多账号凭证调度引擎。
    支持三种轮换模式：
    - off: 固定使用当前活跃账号（默认）
    - failover: 限流故障自动避让。当当前账号遇到 429/6004 限流时，自动在账号池中选择下一个未冷却的就绪账号发起重试
    - roundrobin: 请求级负载均衡轮询。每 N 次请求（或每次）在就绪账号间轮流调度，遭遇限流同样自动故障转移
    """

    def __init__(self, cred_mgr: Any = None, mode: str = "off", rotate_count: int = 1):
        self.cred_mgr = cred_mgr
        self.mode = (mode or "off").lower()
        self.rotate_count = max(1, rotate_count)
        self._req_counter = 0
        self._failover_counter = 0
        self._lock = threading.Lock()

    def get_all_accounts(self) -> list[tuple[str, dict]]:
        if not self.cred_mgr:
            return []
        if hasattr(self.cred_mgr, "list_all_accounts"):
            return self.cred_mgr.list_all_accounts()
        if hasattr(self.cred_mgr, "get_active_session"):
            try:
                s = self.cred_mgr.get_active_session()
                uid = (s.get("account") or {}).get("uid") or "default"
                return [(uid, s)]
            except Exception:
                pass
        return []

    def get_candidate_uids(self, model: str) -> list[str]:
        all_accs = self.get_all_accounts()
        if not all_accs:
            return []
        ready = [uid for uid, _ in all_accs if not _is_account_cooldown(uid, model)]
        return ready

    def get_account_expire_at(self, uid: str) -> int:
        """获取指定账号资产的最早到期时间（Unix 秒），0 表示未知。"""
        for u, session in self.get_all_accounts():
            if u == uid and isinstance(session, dict):
                credit = session.get("credit") or {}
                if isinstance(credit, dict):
                    for k in ("soonest_expire_at", "expire_at", "soonestExpireAt", "expireAt"):
                        if k in credit:
                            ts = _parse_expiry_timestamp(credit[k])
                            if ts > 0:
                                return ts
                for k in ("soonest_expire_at", "expire_at"):
                    if k in session:
                        ts = _parse_expiry_timestamp(session[k])
                        if ts > 0:
                            return ts
        return 0

    def get_candidate_uids_tiered(self, model: str) -> list[str]:
        """三级候选筛选与凭据门禁：
        1. 凭据可用性门禁（ChatGPT 对拍 Direction A）：即时可用（READY_INSTANT）严格优先于待续期（READY_REFRESHABLE）与不可用；
        2. 到期分层：优先消耗最快过期的额度（日粒度 YYYY-MM-DD），避免资产过期作废；
        3. 未知到期日：作为兜底档排在最后。
        """
        all_accs = self.get_all_accounts()
        if not all_accs:
            return []
        ready = [uid for uid, _ in all_accs if not _is_account_cooldown(uid, model)]
        if len(ready) <= 1:
            return ready

        acc_map = dict(all_accs)
        now = int(time.time())
        items = []
        for uid in ready:
            session = acc_map.get(uid) or {}
            readiness = _get_credential_readiness(session)
            exp = 0
            if isinstance(session, dict):
                credit = session.get("credit") or {}
                if isinstance(credit, dict):
                    for k in ("soonest_expire_at", "expire_at", "soonestExpireAt", "expireAt"):
                        if k in credit:
                            ts = _parse_expiry_timestamp(credit[k])
                            if ts > 0:
                                exp = ts
                                break
                if exp == 0:
                    for k in ("soonest_expire_at", "expire_at"):
                        if k in session:
                            ts = _parse_expiry_timestamp(session[k])
                            if ts > 0:
                                exp = ts
                                break
            if exp > now:
                day_key = time.strftime("%Y-%m-%d", time.localtime(exp))
                items.append((uid, exp, day_key, readiness))
            else:
                items.append((uid, 0, "9999-99-99", readiness))

        # 按凭据就绪等级升序、到期日升序、绝对到期时间升序排序
        items.sort(key=lambda x: (x[3], x[2], x[1]))
        return [uid for uid, _, _, _ in items]

    def _get_top_tier_uids(self, uids: list[str]) -> list[str]:
        """从候选列表中筛选出属于最高优先级到期日档位的所有账号列表（用于同档打散防冲撞）。"""
        if len(uids) <= 1:
            return uids
        all_accs = dict(self.get_all_accounts())
        now = int(time.time())
        top_key = None
        top_tier = []
        for uid in uids:
            session = all_accs.get(uid) or {}
            readiness = _get_credential_readiness(session)
            exp = self.get_account_expire_at(uid)
            day_key = time.strftime("%Y-%m-%d", time.localtime(exp)) if exp > now else "9999-99-99"
            composite_key = (readiness, day_key)
            if top_key is None:
                top_key = composite_key
                top_tier.append(uid)
            elif composite_key == top_key:
                top_tier.append(uid)
            else:
                break
        return top_tier

    def get_retry_budget(self, model: str, error_code: int | None = None) -> int:
        """获取重试预算。
        ChatGPT 对拍 P1-4 落地：14003（模型级瞬时繁忙）实施独立轻量重试预算（上限 1 次），
        杜绝 N 个请求并发遭遇模型繁忙时，由于继承普通账号故障的 5 次重试预算而引发 5x~6x 上游重试放大雪崩。
        """
        if self.mode not in ("failover", "roundrobin"):
            return 1
        if error_code == 14003 or str(error_code) in _REQUEST_RATE_CODES:
            return 1
        all_accs = self.get_all_accounts()
        return max(1, min(len(all_accs), 5))

    def resolve_header_overrides(
        self,
        model: str,
        req_account: str | None,
        req_strategy: str | None,
    ) -> tuple[str | None, str | None]:
        """解析请求级控制头（X-WorkBuddy-Account 与 X-WorkBuddy-Strategy）。
        遵循 Fail-Open 铁律与 ChatGPT 审查契约修正：
        - invalid/cooldown Account 不会破坏同请求合法的 Strategy Header（契约修正 A）；
        - 若 Account 指定的账号存在、有效且未处于冷却中，返回 (target_uid, strategy)；
        - 若 Account 指定的账号不存在、未启用、重名或处于冷却中，放弃该 Account（返回 None），保留 strategy；
        - Strategy 若为合法值 ("direct", "round_robin", "roundrobin", "expire_priority", "failover", "off")，返回规范化模式；否则返回 None（回退全局策略）。
        """
        target_uid = None
        if req_account and isinstance(req_account, str):
            cleaned_acc = req_account.strip()
            if cleaned_acc:
                all_accs = self.get_all_accounts()
                exact_uids = [u for u, _ in all_accs if u == cleaned_acc]
                if exact_uids:
                    cand = exact_uids[0]
                    if not _is_account_cooldown(cand, model):
                        target_uid = cand
                    else:
                        _log(f"⚠️ [Header 门禁] X-WorkBuddy-Account 指定账号 {cand[:8]}... 处于冷却中，放弃指定并回退策略", level="debug")
                else:
                    matched_alias = []
                    for u, s in all_accs:
                        if isinstance(s, dict):
                            nick = (s.get("account") or {}).get("nickname")
                            if nick and str(nick).strip() == cleaned_acc:
                                matched_alias.append(u)
                    if len(matched_alias) == 1:
                        cand = matched_alias[0]
                        if not _is_account_cooldown(cand, model):
                            target_uid = cand
                        else:
                            _log(f"⚠️ [Header 门禁] X-WorkBuddy-Account 指定别名账号 {cand[:8]}... 处于冷却中，放弃指定并回退策略", level="debug")
                    elif len(matched_alias) > 1:
                        _log(f"⚠️ [Header 门禁] X-WorkBuddy-Account 别名 '{cleaned_acc}' 存在多个重名账号，视为输入歧义并 Fail-Open", level="debug")

        target_strategy = None
        if req_strategy and isinstance(req_strategy, str):
            cleaned_strat = req_strategy.strip().lower()
            if cleaned_strat in ("round_robin", "roundrobin"):
                target_strategy = "roundrobin"
            elif cleaned_strat in ("direct", "off"):
                target_strategy = "off"
            elif cleaned_strat in ("failover", "expire_priority"):
                target_strategy = cleaned_strat
            else:
                _log(f"⚠️ [Header 门禁] X-WorkBuddy-Strategy 未知取值 '{req_strategy}'，Fail-Open 回退全局配置", level="debug")

        return target_uid, target_strategy

    def select_account(
        self,
        model: str,
        override_uid: str | None = None,
        override_mode: str | None = None,
    ) -> tuple[str, dict]:
        """为即将开始的请求选择账号，返回 (uid, headers)。支持请求级覆盖与全冷却 Half-Open 探针。"""
        with self._lock:
            if not self.cred_mgr:
                raise HTTPException(status_code=503, detail={"error": {"message": "未找到登录凭据，请先在桌面端登录 CodeBuddy/WorkBuddy", "type": "auth_error"}})

            active_uid = getattr(self.cred_mgr, "get_active_uid", lambda: "")()

            # 1. 请求级账号覆盖（优先且直接命中，严禁调用 switch_active_account 污染全局）
            if override_uid:
                all_accs = self.get_all_accounts()
                if any(u == override_uid for u, _ in all_accs):
                    headers = self.cred_mgr.get_headers_for_uid(override_uid) if hasattr(self.cred_mgr, "get_headers_for_uid") else self.cred_mgr.get_headers()
                    _log(f"🎯 [请求级路由] 依 Header 强制指定账号 UID: {override_uid[:8]}... (零全局副作用)")
                    return override_uid, headers

            effective_mode = (override_mode or self.mode or "off").lower()
            if effective_mode == "off":
                return active_uid, self.cred_mgr.get_headers()

            all_accs = self.get_all_accounts()
            if len(all_accs) <= 1:
                return active_uid, self.cred_mgr.get_headers()

            candidates = self.get_candidate_uids_tiered(model)
            if not candidates:
                # 全池冷却分支（契约修正 C）：计算当前有效账号与冷却账号交集，选取最短到期者
                cooldown_uids = [u for u, _ in all_accs if _is_account_cooldown(u, model)]
                if cooldown_uids:
                    best_uid = min(cooldown_uids, key=lambda u: _get_cooldown_reset_ms(u, model))
                    # 单飞探针保护（契约修正 D）：
                    if _acquire_probe(best_uid, model):
                        _log(f"⚡ [Half-Open 探针] 模型 {model} 全池冷却，放行单飞探针 UID: {best_uid[:8]}...")
                        # ⚠️ 探针期间禁止提前切换全局活跃账号（防惊群与污染），仅定向获取该 UID headers
                        headers = self.cred_mgr.get_headers_for_uid(best_uid) if hasattr(self.cred_mgr, "get_headers_for_uid") else self.cred_mgr.get_headers()
                        return best_uid, headers
                    else:
                        _log(f"⚠️ [Half-Open 防惊群] 模型 {model} 最优账号 {best_uid[:8]}... 已有在途探针，当前请求避让回退", level="debug")
                if _is_account_cooldown(active_uid, model):
                    _log(f"🛑 [全池冷却防穿透] 模型 {model} 所有账号均在冷却且探针在途，拒绝穿透", level="debug")
                    return "", {}
                return active_uid, self.cred_mgr.get_headers()

            if effective_mode == "roundrobin":
                self._req_counter += 1
                if self._req_counter % self.rotate_count == 0:
                    cand_list = candidates
                    if active_uid in cand_list:
                        next_idx = (cand_list.index(active_uid) + 1) % len(cand_list)
                        target_uid = cand_list[next_idx]
                    else:
                        target_uid = cand_list[0]
                    if target_uid != active_uid and hasattr(self.cred_mgr, "switch_active_account"):
                        self.cred_mgr.switch_active_account(target_uid)
                        active_uid = target_uid
                        _log(f"🔄 [多账号轮询] 轮换活跃账号至 UID: {active_uid[:8]}...")
                headers = self.cred_mgr.get_headers_for_uid(active_uid) if hasattr(self.cred_mgr, "get_headers_for_uid") else self.cred_mgr.get_headers()
                return active_uid, headers

            elif effective_mode in ("failover", "expire_priority"):
                all_accs_map = dict(all_accs)
                active_unready = (
                    _get_credential_readiness(all_accs_map.get(active_uid) or {}) >= 2
                    if active_uid and active_uid in all_accs_map
                    else False
                )
                healthy_cands = [
                    u for u in candidates
                    if _get_credential_readiness(all_accs_map.get(u) or {}) < 2
                ]
                if _is_account_cooldown(active_uid, model) or (active_unready and healthy_cands) or effective_mode == "expire_priority":
                    pick_pool = healthy_cands if healthy_cands else candidates
                    if pick_pool:
                        top_tier = self._get_top_tier_uids(pick_pool)
                        if len(top_tier) > 1:
                            self._req_counter += 1
                            target_uid = top_tier[self._req_counter % len(top_tier)]
                        else:
                            target_uid = pick_pool[0]
                        if target_uid != active_uid and hasattr(self.cred_mgr, "switch_active_account"):
                            self.cred_mgr.switch_active_account(target_uid)
                            active_uid = target_uid
                            _log(f"🔄 [调度选择] 切换至账号 UID: {active_uid[:8]}... (mode={effective_mode})")
                    else:
                        _log(f"⚠️ [调度选择] 模型 {model} 当前所有账号均在冷却中（全池冷却）")
                headers = self.cred_mgr.get_headers_for_uid(active_uid) if hasattr(self.cred_mgr, "get_headers_for_uid") else self.cred_mgr.get_headers()
                return active_uid, headers

            return active_uid, self.cred_mgr.get_headers()

    def record_failure_and_failover(
        self,
        current_uid: str,
        model: str,
        status_code: int,
        err_text: str,
        attempt: int | None = None,
    ) -> tuple[str, dict] | None:
        """记录失败并触发故障转移。

        遵循 Fail-Open 铁律与 ChatGPT 对拍 P1-4/P1-5 契约：
        - 内容审核违规（11140）不触发换号；
        - 限流/额度耗尽/14003 模型繁忙：写入冷却隔离；
        - 14003 模型繁忙受 request-local 独立轻量重试预算门禁（上限 1 次），杜绝重试风暴；
          使用当前请求自身的 attempt 次数判断，禁止复用进程全局计数器导致多请求互相消耗；
        - 从候选账号池中选出下一个可用账号。
        """
        if _is_account_restriction(status_code, err_text):
            # 11140 风控文书：上游判的是设备/出口，换号只会把下一个号也送进去。
            # 就地停手：写账号冷却（同模型 30 分钟内不再选它）+ 喂全池连坐状态机。
            # 连坐状态按 realm 分桶：CN 扫荡不得把 global 账号一起停掉；
            # 阈值按本域健康号规模缩放，避免大号池被两三个号骗出全池暂停。
            _record_account_restriction(current_uid, model, err_text)
            realm, healthy, known_realms = _restriction_scope_for_accounts(
                self.get_all_accounts(), current_uid, model=model
            )
            _note_account_restriction(
                current_uid,
                realm,
                realm_pool_size=healthy,
                known_realms=known_realms,
            )
            return None
        if _is_content_policy_violation(status_code, err_text):
            return None
        is_rate_limited = (
            _is_rate_limit_signal(status_code, err_text)
            or _is_credit_exhausted_signal(status_code, err_text)
            or _is_account_fault_signal(status_code, err_text)
        )
        is_auth_401 = (status_code == 401)
        if not is_rate_limited and not is_auth_401:
            return None
        if self.mode not in ("failover", "roundrobin"):
            return None

        with self._lock:
            # ChatGPT 对拍 P1-4 落地：14003 模型繁忙受独立轻量重试预算门禁（上限 1 次）。
            # 优先使用 request-local 的 attempt 次数（若传入），杜绝全局计数器互相干扰；
            err_code = None
            try:
                d = json.loads(err_text)
                if isinstance(d, dict):
                    err_code = _authoritative_code(d) or d.get("code")
            except Exception:
                pass

            budget = self.get_retry_budget(model, error_code=err_code)
            current_attempt = attempt if attempt is not None else self._failover_counter
            if current_attempt >= budget:
                _log(f"⚠️ [{model}] 已达重试预算上限 ({budget}次, err_code={err_code})，停止换号重试", level="debug")
                if not is_auth_401 or is_rate_limited:
                    _record_rate_limit(model, err_text, uid=current_uid, status_code=status_code)
                return None

            if not is_auth_401 or is_rate_limited:
                _record_rate_limit(model, err_text, uid=current_uid, status_code=status_code)
            if not self.cred_mgr:
                return None
            all_accs = self.get_all_accounts()
            if len(all_accs) <= 1:
                return None

            candidates = [u for u in self.get_candidate_uids_tiered(model) if u != current_uid]
            if is_auth_401:
                acc_map = dict(all_accs)
                candidates = [u for u in candidates if _get_credential_readiness(acc_map.get(u) or {}) < 2]
            if not candidates:
                _log(f"⚠️ [多账号调度] 账号 {current_uid[:8] if current_uid else '当前'}... 失败 (HTTP {status_code})，但无其他可用就绪账号")
                return None

            # 外部架构审查防雪崩优化：在同最高优先级层内轮换平摊，避免所有并发请求同时冲撞同一账号
            top_tier = self._get_top_tier_uids(candidates)
            if len(top_tier) > 1:
                self._failover_counter += 1
                next_uid = top_tier[self._failover_counter % len(top_tier)]
            else:
                self._failover_counter += 1
                next_uid = candidates[0]
            if hasattr(self.cred_mgr, "switch_active_account"):
                self.cred_mgr.switch_active_account(next_uid)
            new_headers = self.cred_mgr.get_headers_for_uid(next_uid) if hasattr(self.cred_mgr, "get_headers_for_uid") else self.cred_mgr.get_headers()
            _log(f"🔄 [故障自动切换] 账号 {current_uid[:8] if current_uid else ''}... 触发限流，切换至备用账号 {next_uid[:8]}... 并重试")
            return next_uid, new_headers



async def _failover_jitter(rid: str = "") -> None:
    """重试前的防风控微抖动（随机休眠 0.5~1.2s），降低同设备同 IP 毫秒级突发请求的风控关联度。

    触发场景有两类，文案不写死具体哪一种：
    ① 多账号 failover 切号后重试；② 空拒答的同账号重试（不切号）。
    """
    if not CONFIG.get("failover_jitter", True):
        return
    jitter = random.uniform(0.5, 1.2)
    prefix = f"[{rid}] " if rid else ""
    _log(f"{prefix}⏳ 防关联防风控抖动：等待 {jitter:.2f}s 后重试...")
    await asyncio.sleep(jitter)


_ACCOUNT_ROTATOR: Optional[AccountRotator] = None


def _get_rotator() -> AccountRotator:
    """获取账号调度器，配置以 GUI 的 settings.json 为运行时真源。

    优先级：settings.json（热读，改完即生效）> CLI 参数/环境变量（启动默认值）。
    这样用户在控制台切换调度策略后，无需重启内核即可生效。
    """
    global _ACCOUNT_ROTATOR
    disk = load_app_settings()
    mode = str(disk.get("rotate_mode") or CONFIG.get("rotate_mode") or "off").lower()
    if mode not in ("off", "failover", "roundrobin"):
        mode = "off"
    count = max(1, _safe_int(disk.get("rotate_count"), _safe_int(CONFIG.get("rotate_count"), 1)))

    if _ACCOUNT_ROTATOR is None:
        _ACCOUNT_ROTATOR = AccountRotator(cred_mgr=CONFIG.get("cred"), mode=mode, rotate_count=count)
    else:
        _ACCOUNT_ROTATOR.cred_mgr = CONFIG.get("cred")
        _ACCOUNT_ROTATOR.mode = mode
        _ACCOUNT_ROTATOR.rotate_count = count
    return _ACCOUNT_ROTATOR


def _select_account_sync(rotator, cred, model_name, override_uid, override_strat):
    """同步的账号选择逻辑（内部可能做 token 刷新网络 I/O 与 turing 子进程调用）。

    由调用方经 ``asyncio.to_thread`` 在工作线程中执行，避免阻塞事件循环
    （P0-1：同步刷新曾冻结整个网关 15–20 秒）。
    """
    if rotator:
        return rotator.select_account(
            model_name, override_uid=override_uid, override_mode=override_strat
        )
    return (getattr(cred, "get_active_uid", lambda: "")(), cred.get_headers())


def _rolling_usage(model: str) -> dict:
    """内存 ring 聚合该模型今日(UTC+8)及近 5h/24h 的成功请求与 tokens。

    文件只做增量同步（stat + 尾部读），无新增时零 IO；文件缺失则退化为纯内存聚合。
    """
    path = CONFIG.get("usage_log")
    if not path:
        return {}
    with _USAGE_LOCK:
        if os.path.exists(path):
            _sync_usage_ring_locked()
        records = list(_USAGE_RING) if _USAGE_RING_SOURCE == path else []
    now_ms = time.time() * 1000
    tz8 = datetime.timezone(datetime.timedelta(hours=8))
    now_dt = datetime.datetime.now(tz8)
    today_start_ms = now_dt.replace(hour=0, minute=0, second=0, microsecond=0).timestamp() * 1000
    is_night_free = (now_dt.hour >= 23 or now_dt.hour < 8)

    reqs_today = tok_today = err_today = 0
    reqs5 = reqs24 = tok5 = tok24 = err5 = 0
    last429 = None
    for (ts, m, ok, tokens, error) in records:
        if not ts or m != model or (now_ms - ts) > 24 * 3600 * 1000:
            continue
        if ok:
            reqs24 += 1
            tok24 += tokens
            if (now_ms - ts) <= 5 * 3600 * 1000:
                reqs5 += 1
                tok5 += tokens
            if ts >= today_start_ms:
                reqs_today += 1
                tok_today += tokens
        elif error == "HTTP 429":
            if (now_ms - ts) <= 5 * 3600 * 1000:
                err5 += 1
            if ts >= today_start_ms:
                err_today += 1
            if last429 is None or ts > last429:
                last429 = ts
    return {
        "reqsToday": reqs_today,
        "tokensToday": tok_today,
        "err429_today": err_today,
        "reqs5h": reqs5,
        "reqs24h": reqs24,
        "tokens5h": tok5,
        "tokens24h": tok24,
        "err429_5h": err5,
        "last429Local": time.strftime("%m-%d %H:%M:%S", time.localtime(last429 / 1000)) if last429 else None,
        "nightFree": is_night_free,
    }


@app.post("/api/desensitize_check")
async def api_desensitize_check(request: Request,
                                authorization: Optional[str] = Header(default=None),
                                x_api_key: Optional[str] = Header(default=None, alias="X-Api-Key")):
    """11128 毒历史自查（只诊断不改写）：逐条报告 messages 里会被脱敏的文本。

    用户把可疑会话的 messages 贴进来，即可定位哪条 system/assistant 历史
    带客户端指纹，回客户端 state.db 修那条消息或放弃会话。
    """
    _check_auth(authorization, x_api_key)
    try:
        payload = await request.json()
    except Exception as e:
        raise HTTPException(status_code=400, detail={"error": {"message": f"bad json: {e}", "type": "invalid_request_error"}})
    messages = (payload or {}).get("messages")
    if not isinstance(messages, list):
        raise HTTPException(status_code=400, detail={"error": {"message": "messages must be a list", "type": "invalid_request_error"}})
    results = scan_messages(messages)
    return {"poisoned": bool(results), "results": results}


@app.get("/api/rate_limit")
async def api_rate_limit(
    authorization: Optional[str] = Header(default=None),
    x_api_key: Optional[str] = Header(default=None, alias="X-Api-Key"),
):
    """各模型上游频率限制（6004）状态与滚动用量观测（只读，不消耗配额）。"""
    _check_auth(authorization, x_api_key)
    models: dict[str, dict] = {}
    now_ms = time.time() * 1000
    with _RATE_LIMIT_LOCK:
        snapshot = dict(_RATE_LIMIT_STATE)
        cooldown_items = list(_ACCOUNT_COOLDOWNS.items())

    curr_active_uid = ""
    try:
        if CONFIG.get("cred"):
            curr_active_uid = getattr(CONFIG["cred"], "get_active_uid", lambda: "")() or ""
            if not curr_active_uid and hasattr(CONFIG["cred"], "get_active_session"):
                s = CONFIG["cred"].get_active_session()
                curr_active_uid = (s.get("account") or {}).get("uid") or ""
    except Exception:
        pass

    # 活跃账号真源对齐：若当前活跃账号在某模型上确实处于冷却中，优先以当前账号自己的条目为准
    active_cooldowns_map: dict[str, dict] = {}
    if curr_active_uid:
        for (u, m), ent in cooldown_items:
            if u == curr_active_uid and ent.get("resetAtMs", 0) > now_ms:
                active_cooldowns_map[m] = ent

    # 汇总待报告模型集合（保留 snapshot 顺序，追加仅在 active_cooldowns_map 中的模型）
    all_models = list(snapshot.keys())
    for m in active_cooldowns_map:
        if m not in snapshot:
            all_models.append(m)

    for model in all_models:
        if model in active_cooldowns_map:
            e = active_cooldowns_map[model]
            is_active_limited = True
        else:
            e = snapshot.get(model)
            if not e:
                continue
            rem_tmp = max(0, int((e["resetAtMs"] - now_ms) / 1000))
            if rem_tmp > 0:
                is_active_limited = (e.get("uid") == curr_active_uid) if curr_active_uid else True
            else:
                is_active_limited = False

        remaining = max(0, int((e["resetAtMs"] - now_ms) / 1000))
        lim_uid = e.get("uid") or ""
        lim_nick = e.get("nickname") or ""
        if not lim_nick and lim_uid:
            lim_nick = _get_account_nickname(lim_uid)

        # 冷却已结束的条目仅为历史痕迹：state 由 ok 细化为 expired，
        # 使消费方能区分「当前正被限 / 历史曾限过（已恢复）／从未限过（无条目）」。
        # 注意：resetLocal/message 必须保留——前端用它展示「冷却已于 X 结束」。
        models[model] = {
            "state": "limited" if remaining > 0 else "expired",
            "resetAt": datetime.datetime.fromtimestamp(
                e["resetAtMs"] / 1000, tz=datetime.timezone.utc
            ).isoformat(),
            "resetLocal": e["resetLocal"],
            "remainingSec": remaining,
            "message": e["message"],
            "lastSeenLocal": time.strftime("%m-%d %H:%M:%S", time.localtime(e["lastSeenMs"] / 1000)),
            "limitedUid": lim_uid,
            "limitedNickname": lim_nick,
            "isActiveAccountLimited": is_active_limited,
        }

    cooldown_accounts = []
    for (u, m), ent in cooldown_items:
        rem = max(0, int((ent.get("resetAtMs", 0) - now_ms) / 1000))
        if rem > 0:
            cooldown_accounts.append({
                "uid": u,
                "model": m,
                "nickname": ent.get("nickname") or _get_account_nickname(u),
                "resetAt": datetime.datetime.fromtimestamp(
                    ent["resetAtMs"] / 1000, tz=datetime.timezone.utc
                ).isoformat(),
                "resetLocal": ent.get("resetLocal", ""),
                "remainingSec": rem,
            })
    # 活跃凭据对应的账号昵称（辅助定位多账号场景）
    nickname = ""
    try:
        cred = CONFIG.get("cred")
        if cred is not None:
            session = cred.get_active_session()
            nickname = (session.get("account") or {}).get("nickname") or ""
    except Exception:
        pass

    tz8 = datetime.timezone(datetime.timedelta(hours=8))
    now_dt = datetime.datetime.now(tz8)
    is_night_free = (now_dt.hour >= 23 or now_dt.hour < 8)

    rotator = _get_rotator()
    all_accs = rotator.get_all_accounts()
    soonest_exp = 0
    soonest_day = ""
    now_sec = int(time.time())
    for u, _ in all_accs:
        exp = rotator.get_account_expire_at(u)
        if exp > now_sec:
            if soonest_exp == 0 or exp < soonest_exp:
                soonest_exp = exp
    if soonest_exp > 0:
        soonest_day = time.strftime("%Y-%m-%d", time.localtime(soonest_exp))

    rotation_info = {
        "mode": rotator.mode,
        "rotate_count": rotator.rotate_count,
        "accounts_count": len(all_accs),
        "soonest_expire_day": soonest_day or None,
        "active_uid": getattr(CONFIG.get("cred"), "get_active_uid", lambda: "")() if CONFIG.get("cred") else "",
        # 配置来源标注：hot = 已从 settings.json 热读到（改完即生效）；default = 回退到启动参数
        "config_source": "hot" if load_app_settings().get("rotate_mode") else "default",
    }

    # 降级感知：最近发生的静默降级（requested → actual），供插件/控制台展示
    # 「你以为在用的模型 ≠ 实际模型」。内存记录，随内核重启清零。
    # 锁内快照：写入侧在同一锁内增删/淘汰条目，无锁遍历存在竞争窗口。
    with _FALLBACK_LOCK:
        fallback_snapshot = {
            req: {
                "actual": ev["actual"],
                "reason": ev["reason"],
                "count": ev["count"],
                "lastLocal": time.strftime("%m-%d %H:%M:%S", time.localtime(ev["lastMs"] / 1000)),
            }
            for req, ev in _FALLBACK_EVENTS.items()
        }
    return {
        "models": models,
        "accountCooldowns": cooldown_accounts,
        "rollingUsage": {m: _rolling_usage(m) for m in snapshot or {}},
        "nightFree": is_night_free,
        "nightWindow": {
            "active": is_night_free,
            "start": "23:00",
            "end": "08:00",
            "desc": "指定模型 23:00–次日08:00 免积分",
            "scope": "specific_models",
        },
        "nickname": nickname,
        "serverTime": now_dt.strftime("%Y-%m-%d %H:%M:%S"),
        "rotation": rotation_info,
        "fallbacks": fallback_snapshot,
        "server": {
            "maxBodyMb": MAX_BODY_MB,
            "userAgent": USER_AGENT,
            "protocols": ["chat", "messages", "responses"],
        },
    }


class DeferredHeaderStreamingResponse(StreamingResponse):
    """首包延迟确认流式响应：
    挂起 http.response.start 直至首个 chunk 就绪。
    使得流式首连阶段遭遇 429 触发透明 failover 切号时，能够在发送 HTTP 响应头前准确同步最终生效的
    X-WorkBuddy-Active-Account，杜绝流式 failover 响应头错配漏洞。
    """
    async def stream_response(self, send: Any) -> None:
        iterator = self.body_iterator.__aiter__()
        try:
            first_chunk = await iterator.__anext__()
        except StopAsyncIteration:
            await send({"type": "http.response.start", "status": self.status_code, "headers": self.raw_headers})
            await send({"type": "http.response.body", "body": b"", "more_body": False})
            return

        await send({"type": "http.response.start", "status": self.status_code, "headers": self.raw_headers})
        if not isinstance(first_chunk, bytes | memoryview):
            first_chunk = first_chunk.encode(self.charset)
        await send({"type": "http.response.body", "body": first_chunk, "more_body": True})

        async for chunk in iterator:
            if not isinstance(chunk, bytes | memoryview):
                chunk = chunk.encode(self.charset)
            await send({"type": "http.response.body", "body": chunk, "more_body": True})
        await send({"type": "http.response.body", "body": b"", "more_body": False})


@app.get("/api/snapshots")
async def api_snapshots(limit: int = 100,
                        authorization: Optional[str] = Header(default=None),
                        x_api_key: Optional[str] = Header(default=None, alias="X-Api-Key")):
    """最近请求快照（最新在前，默认 100 条）。鉴权与 /api/rate_limit 同款。"""
    _check_auth(authorization, x_api_key)
    path = CONFIG.get("snapshots_log") or ""
    out = []
    try:
        if path and os.path.exists(path):
            with open(path, "r", encoding="utf-8") as f:
                lines = f.readlines()
            for line in lines[-max(1, min(limit, 500)):]:
                try:
                    out.append(json.loads(line))
                except Exception:
                    continue
    except OSError:
        pass
    out.reverse()
    return {"snapshots": out, "total": len(out)}


@app.get("/v1/models")
async def list_models(authorization: Optional[str] = Header(default=None),
                     x_api_key: Optional[str] = Header(default=None, alias="X-Api-Key"),
                     request: Request = None):  # type: ignore
    _check_auth(authorization, x_api_key)
    dynamic_models = await _fetch_remote_models()
    settings = _load_model_settings()
    custom_models = list(settings.keys())
    all_models = _merge_model_ids(DEFAULT_MODELS, dynamic_models, custom_models)
    # 剔除别名行：MODEL_MAP 中映射到其他正式名的键（如 hy3 -> hy3-x）只作请求侧
    # 兼容存在，列表只上报正式名，避免同一模型出现多行。
    all_models = [m for m in all_models if MODEL_MAP.get(m, m) == m]
    # 可用性感知：默认 all（全量 + availability 标记）；available 模式剔除不可用模型。
    # 优先级：settings.json（热读）> 启动 CLI 兜底参数。
    list_mode = _normalize_list_mode(
        (load_app_settings() or {}).get("model_list_mode") or CONFIG.get("model_list_mode")
    )
    unavailable = _effective_unavailable(_active_uid())
    data = []
    for m in all_models:
        if list_mode == "available" and m in unavailable:
            continue
        item = {"id": m, "object": "model", "created": 1700000000, "owned_by": "codebuddy",
                "availability": "unavailable" if m in unavailable else "available"}
        ctx = _reported_context_length(m, settings, _MODELS_WINDOWS)
        if ctx is not None:
            item["context_length"] = ctx
        data.append(item)
    if request is not None and (bool(request.headers.get("anthropic-version")) or "beta" in request.query_params):
        anthropic_data = [
            {
                "type": "model",
                "id": item["id"],
                "display_name": item["id"],
                "created_at": "2025-01-01T00:00:00Z",
            }
            for item in data
        ]
        return {
            "data": anthropic_data,
            "has_more": False,
            "first_id": anthropic_data[0]["id"] if anthropic_data else None,
            "last_id": anthropic_data[-1]["id"] if anthropic_data else None,
        }
    return {"object": "list", "data": data}


_MAX_CHAT_OUTPUT_LIMIT = (1 << 53) - 1


def _resolve_chat_output_limit(payload: dict) -> tuple[int | None, Optional[JSONResponse]]:
    """校验 max_tokens 与 max_completion_tokens 并归一化为上游认可的 max_tokens。"""
    limit: int | None = None
    for param in ("max_tokens", "max_completion_tokens"):
        val = payload.get(param)
        if val is None:
            continue
        if type(val) is not int or val < 1 or val > _MAX_CHAT_OUTPUT_LIMIT:
            return None, JSONResponse(
                status_code=400,
                content={"error": {
                    "message": f"{param} must be an integer between 1 and {_MAX_CHAT_OUTPUT_LIMIT}",
                    "type": "invalid_request_error",
                    "param": param,
                }},
            )
        if limit is not None and val != limit:
            return None, JSONResponse(
                status_code=400,
                content={"error": {
                    "message": "max_tokens and max_completion_tokens must match when both are provided",
                    "type": "invalid_request_error",
                    "param": param,
                }},
            )
        limit = val
    return limit, None


def _apply_custom_model_settings(body: dict, model_name: str, mapped_model: str) -> None:
    """将控制台 model_settings.json 显式配置（思考强度/上下文限制）应用到三条路由请求体。"""
    user_settings = _load_model_settings()
    custom_cfg = user_settings.get(model_name) or user_settings.get(mapped_model) or {}

    custom_effort = custom_cfg.get("reasoning_effort")
    if custom_effort:
        if custom_effort == "disable":
            body.pop("reasoning_effort", None)
            body["chat_template_kwargs"] = {"enable_thinking": False}
        else:
            body["reasoning_effort"] = custom_effort
            if "chat_template_kwargs" not in body:
                body["chat_template_kwargs"] = {"enable_thinking": True}

    custom_ctx = custom_cfg.get("context_window")
    if custom_ctx and isinstance(custom_ctx, int) and custom_ctx > 0:
        if "max_tokens" not in body:
            body["max_tokens"] = min(custom_ctx, 64000)


def _should_retry_nonstream_tool_calls(collected: dict, attempt: int, max_attempts: int, rid: str) -> bool:
    """非流式聚合若检测到 tool_calls 损坏且仍有重试预算，记录告警并返回 True 触发重试。"""
    if attempt >= max_attempts - 1:
        return False
    choice = (collected.get("choices") or [{}])[0]
    msg = choice.get("message") or {}
    tcs = msg.get("tool_calls") or []
    if not tcs:
        return False
    valid, reason = _validate_tool_calls(tcs)
    if valid:
        return False
    _log(f"[{rid}] ⚠️ 非流式聚合检测到 tool_calls 损坏 ({reason})，自动重试 ({attempt + 1}/{max_attempts})...")
    return True


@app.post("/v1/chat/completions")
async def chat_completions(request: Request,
                           authorization: Optional[str] = Header(default=None),
                           x_api_key: Optional[str] = Header(default=None, alias="X-Api-Key")):
    _check_auth(authorization, x_api_key)
    cred = _cred()

    raw_body = await request.body()
    if len(raw_body) > MAX_BODY_BYTES:
        raise HTTPException(
            status_code=413,
            detail={
                "error": {
                    "message": f"request body size ({len(raw_body)} bytes) exceeds limit of {MAX_BODY_BYTES} bytes ({MAX_BODY_MB:g} MB)",
                    "type": "invalid_request_error",
                    "code": "request_body_too_large",
                }
            },
        )
    try:
        payload = json.loads(raw_body)
    except Exception as e:
        raise HTTPException(status_code=400, detail={"error": {"message": f"bad json: {e}", "type": "invalid_request_error"}})
    if not isinstance(payload, dict):
        raise HTTPException(status_code=400, detail={"error": {"message": "request body must be a JSON object", "type": "invalid_request_error"}})

    _snap_context("/v1/chat/completions", payload)
    messages = payload.get("messages") or []
    if not messages:
        raise HTTPException(status_code=400, detail={"error": {"message": "messages is required", "type": "invalid_request_error"}})

    # 构造后端 body：只透传已知的合法字段
    client_wants_stream = bool(payload.get("stream"))
    out_limit, limit_err = _resolve_chat_output_limit(payload)
    if limit_err is not None:
        return limit_err
    body = {k: payload[k] for k in PASSTHROUGH_BODY_KEYS if k in payload}
    if out_limit is not None:
        body["max_tokens"] = out_limit
    if body.get("tools"):
        body["tools"] = _harden_tools_schema(body["tools"])
    body["model"] = _normalize_model_name(body.get("model"))
    if "messages" in body:
        body["messages"] = await _inline_remote_images(body["messages"])
    # 后端只支持流式：始终以 stream=True 调后端，非流式由转换器聚合
    body["stream"] = True
    if "stream_options" not in body:
        body["stream_options"] = {"include_usage": True}

    # 可选：脱敏。缓解客户端合规模板（如 ZCode 的 system 声明）被后端误判为敏感词。
    # system+assistant 角色里的"合规声明高频词/竞争品牌词"插入零宽空格，不改用户输入。
    # （assistant 历史回复实测同样触发 11128 拦截，借鉴 DistPub/workbuddy2api）
    if CONFIG.get("desensitize"):
        body = desensitize_body(body, roles=("system", "assistant"))

    # 日志：请求摘要
    model_name = _normalize_model_name(payload.get("model"))
    mapped_model = MODEL_MAP.get(model_name, model_name)
    body["model"] = mapped_model

    # DeepSeek 思维链开关注入与多轮 reasoning_content 一致性回填（防 11133 与思维链丢失）
    body = inject_thinking(body)
    body = backfill_reasoning_content(body)

    # 快速模式（Fast Mode / service_tier 支持）：仅 priority 与 fast 触发；auto 保持系统自动选择语义
    is_fast_mode = (
        (payload.get("service_tier") in ("priority", "fast"))
        or (payload.get("speed") == "fast")
        or (payload.get("fast_mode") is True)
    )
    if is_fast_mode and mapped_model in ("auto", "default", "default-model"):
        mapped_model = "fast-model"
        body["model"] = mapped_model

    # 应用用户在控制台配置的自定义参数（上下文限制/思考强度等）
    _apply_custom_model_settings(body, model_name, mapped_model)

    tool_names = [t.get("function", {}).get("name") for t in (payload.get("tools") or [])
                  if isinstance(t, dict)]
    last_user = _last_user_text(messages)
    rid = os.urandom(4).hex()
    fast_tag = " | ⚡fast_mode" if is_fast_mode else ""
    _log(f"[{rid}] ▶ REQUEST {model_name}{fast_tag} | stream={client_wants_stream} | msgs={len(messages)}" + (f" | tools={tool_names}" if tool_names else ""))
    if last_user:
        _log(f"[{rid}] last_user={_truncate(last_user, 60)!r}", level="debug")
    # 完整请求体（发往后端的实际内容；若启用脱敏，这里已是脱敏后）
    _log_payload(f"[{rid}] ── REQUEST BODY (发往后端) ──\n{json.dumps(body, ensure_ascii=False, indent=2)}")

    rotator = _get_rotator()
    req_account = request.headers.get("x-workbuddy-account")
    req_strategy = request.headers.get("x-workbuddy-strategy")
    override_uid, override_strat = (
        rotator.resolve_header_overrides(model_name, req_account, req_strategy)
        if rotator
        else (None, None)
    )
    uid, headers = await asyncio.to_thread(
        _select_account_sync, rotator, cred, model_name, override_uid, override_strat
    )
    if not headers:
        return _all_cooldown_response("openai", model_name)
    active_hdr = {"X-WorkBuddy-Active-Account": uid} if uid else {}
    url = _upstream_url(UPSTREAM_CHAT_PATH, headers)
    t0 = time.time()

    has_tools = bool(payload.get("tools"))
    need_tool_repair = client_wants_stream and has_tools and CONFIG.get("repair_stream_tools", True)
    _pacer = _get_pacer()
    pacer_ctx = _pacer.acquire(model_name) if _pacer else None

    if client_wants_stream and not need_tool_repair:
        resp = None

        def _sync_stream_hdr(new_uid: str):
            if resp and new_uid:
                resp.raw_headers = [
                    (k, v) for k, v in resp.raw_headers if k.lower() != b"x-workbuddy-active-account"
                ] + [(b"x-workbuddy-active-account", new_uid.encode("utf-8"))]

        async def _paced_stream():
            stream_entered = False
            try:
                if pacer_ctx:
                    await pacer_ctx.__aenter__()
                stream_entered = True
                async for chunk in _stream_upstream(url, headers, body, model_name, t0, rid, rotator=rotator, uid=uid, requested_model=model_name, on_account_switched=_sync_stream_hdr):
                    yield chunk
            finally:
                if uid and not stream_entered:
                    _release_probe(uid, model_name)
                if pacer_ctx:
                    await pacer_ctx.__aexit__(None, None, None)

        resp = DeferredHeaderStreamingResponse(
            _paced_stream(),
            media_type="text/event-stream",
            headers={"Cache-Control": "no-cache", "X-Accel-Buffering": "no", **active_hdr},
        )
        return resp

    if client_wants_stream and need_tool_repair:
        resp = None

        def _sync_safe_hdr(new_uid: str):
            if resp and new_uid:
                resp.raw_headers = [
                    (k, v) for k, v in resp.raw_headers if k.lower() != b"x-workbuddy-active-account"
                ] + [(b"x-workbuddy-active-account", new_uid.encode("utf-8"))]

        async def _paced_safe_stream():
            try:
                if pacer_ctx:
                    await pacer_ctx.__aenter__()
                async for chunk in _safe_stream_upstream(url, headers, body, model_name, t0, rid, rotator=rotator, uid=uid, requested_model=model_name, on_account_switched=_sync_safe_hdr):
                    yield chunk
            finally:
                if uid:
                    _release_probe(uid, model_name)
                if pacer_ctx:
                    await pacer_ctx.__aexit__(None, None, None)

        resp = DeferredHeaderStreamingResponse(
            _paced_safe_stream(),
            media_type="text/event-stream",
            headers={"Cache-Control": "no-cache", "X-Accel-Buffering": "no", **active_hdr},
        )
        return resp

    # 非流式：后端只支持流式，这里把后端 SSE 聚合成单个 chat.completion 响应
    probe_uid = uid
    retry_budget = rotator.get_retry_budget(model_name)
    max_attempts = retry_budget + 1
    blank_retries = 0
    fallback_tried = False
    auth_refresh_tried = False
    actual_model = body["model"]
    fallback_reason = None
    collected = None
    ttft_ms = None

    try:
        for attempt in range(max_attempts):
            # 换号后按新账号的区域重算主机（池内可能同时有国内版与国际版账号）
            url = _upstream_url(UPSTREAM_CHAT_PATH, headers)
            _ensure_intl_system(body, headers)
            try:
                async with (pacer_ctx if pacer_ctx else nullcontext()):
                    async with _shared_client_ctx(timeout=_SHARED_TIMEOUT_DEFAULT) as c:
                        async with c.stream("POST", url, headers=headers, json=body) as r:
                            if r.status_code != 200:
                                raw = await r.aread()
                                err_str = raw.decode('utf-8', 'replace')
                                _log(f"[{rid}] ✗ HTTP {r.status_code} | {model_name} | {_truncate(err_str, 200)}")
                                _log(f"[{rid}] ── ERROR BODY ──\n{err_str}", level="debug")
                                if r.status_code == 401 and not auth_refresh_tried and attempt < max_attempts - 1:
                                    auth_refresh_tried = True
                                    refreshed_hdrs = await _async_recover_session_on_401(cred, uid, rid)
                                    if refreshed_hdrs:
                                        headers = refreshed_hdrs
                                        continue
                                if _is_content_policy_violation(r.status_code, err_str):
                                    _log(f"[{rid}] ⚠️ 上游内容安全审核拦截 (11140)，不切号直接返回客户端")
                                    _record_usage(actual_model, False, t0, error="HTTP 400 (11140 content rejected)",
                                                  requested_model=model_name, fallback_reason=fallback_reason)
                                    return JSONResponse(status_code=400, content=_safe_err_raw(raw, r.status_code))
                                _record_rate_limit(model_name, err_str, uid=uid, status_code=r.status_code)
                                if not fallback_tried and _is_unauthorized_model_error(r.status_code, err_str) and body.get("model") in GPT_FALLBACK_MAP:
                                    fallback_tried = True
                                    fb = GPT_FALLBACK_MAP[body["model"]]
                                    fallback_reason = "11102 unauthorized"
                                    actual_model = fb
                                    _mark_model_unavailable(body["model"], uid=uid)  # 运行时学习
                                    _record_fallback_event(model_name, actual_model, fallback_reason)  # 降级感知
                                    _log(f"[{rid}] ⚠️ 原请求模型 {model_name} (映射: {body['model']}) 上游未授权 (11102)，平滑降级至实际模型 {actual_model} 重试 (原因: {fallback_reason})")
                                    body["model"] = fb
                                    continue
                                elif _is_unauthorized_model_error(r.status_code, err_str):
                                    # 11102 且不在降级映射表：无降级可走，但**必须记账**。降级分支内的记账只覆盖
                                    # GPT_FALLBACK_MAP 的 7 个模型；其余（实测 gemini-3.5-flash 无海外授权、
                                    # deepseek-v4.1-flash-sg 上游无此 id）此前直接落到错误返回、从不记账，于是
                                    # model_list_mode=available 的清单会继续把它标成 available —— 清单里看得见、
                                    # 点了就 400（踩雷不记账）。此处只记账，**不**引入静默降级（语义另议）。
                                    _mark_model_unavailable(body.get("model") or model_name, uid=uid)
                                if attempt < max_attempts - 1:
                                    failover = _call_failover(rotator, uid, model_name, r.status_code, err_str, attempt=attempt)
                                    if failover:
                                        uid, headers = failover
                                        await _failover_jitter(rid)
                                        continue
                                # 不可重试：直接按 OpenAI 协议形状返回，且不再回到循环（确定性 4xx 重发只会白烧上游额度）
                                _record_usage(actual_model, False, t0, error=f"HTTP {r.status_code}",
                                              requested_model=model_name, fallback_reason=fallback_reason)
                                return JSONResponse(status_code=r.status_code, content=_openai_error_body(raw, r.status_code))
                            collected, ttft_ms = await _collect_stream(r, t0)
                            if _should_retry_nonstream_tool_calls(collected, attempt, max_attempts, rid):
                                collected = None
                                ttft_ms = None
                                await _failover_jitter(rid)
                                continue
                            # 空拒答（上游抽样误伤）：同账号重试，绝不切号（切号只会白烧另一账号额度）
                            if _is_blank_refusal(collected) and blank_retries < _BLANK_REFUSAL_MAX_RETRIES and attempt + 1 < max_attempts:
                                blank_retries += 1
                                _log(f"[{rid}] ⚠️ 上游抽样空拒答 (finish={collected['choices'][0].get('finish_reason')}, "
                                     f"tokens=0, 正文仅拒答文案)，同账号重试 "
                                     f"({blank_retries}/{_BLANK_REFUSAL_MAX_RETRIES})...")
                                collected = None
                                ttft_ms = None
                                await _failover_jitter(rid)
                                continue
                            break
            except HTTPException as e:
                _record_usage(actual_model, False, t0, error=f"HTTP {e.status_code}",
                              requested_model=model_name, fallback_reason=fallback_reason)
                try:
                    _dl = json.dumps(e.detail, ensure_ascii=False) if not isinstance(e.detail, str) else e.detail
                    _record_rate_limit(model_name, _dl, uid=uid)
                except Exception:
                    pass
                raise
            except httpx.HTTPError as e:
                err_payload = getattr(e, "raw", None) or str(e)
                if isinstance(e, UpstreamInBandError) and _is_content_policy_violation(200, err_payload):
                    _log(f"[{rid}] ⚠️ 上游带内内容安全审核拦截 (11140)，不切号直接返回客户端")
                    _record_usage(actual_model, False, t0, error="HTTP 400 (11140 content rejected)",
                                  requested_model=model_name, fallback_reason=fallback_reason)
                    return JSONResponse(status_code=400, content=_safe_err_raw(err_payload.encode("utf-8", "replace"), 400))
                err_status = 200 if isinstance(e, UpstreamInBandError) else 502
                failover_attempted = bool(rotator and attempt < max_attempts - 1)
                if failover_attempted:
                    failover = _call_failover(rotator, uid, model_name, err_status, err_payload, attempt=attempt)
                    if failover:
                        uid, headers = failover
                        await _failover_jitter(rid)
                        continue
                if isinstance(e, UpstreamInBandError):
                    _record_inband_penalty(rotator, uid, model_name, err_payload, failover_attempted)
                _log(f"[{rid}] ✗ 网络错误 | {model_name} | {e}")
                _record_usage(actual_model, False, t0, error=f"upstream error: {e}",
                              requested_model=model_name, fallback_reason=fallback_reason)
                return JSONResponse(status_code=502, content={"error": {"message": f"upstream error: {e}", "type": "upstream_error"}})
            except Exception as e:
                _record_usage(actual_model, False, t0, error=f"{type(e).__name__}: {e}",
                              requested_model=model_name, fallback_reason=fallback_reason)
                raise
    finally:
        if probe_uid:
            _release_probe(probe_uid, model_name)
    if collected is None:
        raise HTTPException(status_code=502, detail={"error": {"message": "failed to collect upstream response", "type": "upstream_error"}})
    _log_finish(model_name, t0, collected, rid, actual_model=actual_model, fallback_reason=fallback_reason)
    # 成功证据归实际调用的正式名（含别名映射与 fallback），不覆盖原模型的 11102。
    _mark_model_available(body["model"], uid=uid)
    if uid:
        _clear_account_cooldown(uid, model_name, req_start_ms=t0 * 1000)
    # 用量统计：成功请求记一行（usage 与 _log_finish 取同一来源）
    _u = collected.get("usage") or {}
    _cr, _cw = _usage_cache_counts(_u)
    _record_usage(actual_model, True, t0,
                  input_tokens=_u.get("prompt_tokens"),
                  output_tokens=_u.get("completion_tokens"),
                  ttft_ms=ttft_ms,
                  requested_model=model_name,
                  fallback_reason=fallback_reason,
                  cache_read_tokens=_cr, cache_write_tokens=_cw,
                  snapshot_resp=_snapshot_excerpt(collected))
    resp_headers = {"X-WorkBuddy-Active-Account": uid} if uid else {}
    if actual_model != model_name:
        resp_headers["X-Actual-Model"] = actual_model
        resp_headers["X-Requested-Model"] = model_name
        resp_headers["X-Fallback-Reason"] = fallback_reason or "11102 unauthorized"
    return JSONResponse(content=collected, headers=resp_headers or None)


@app.post("/v1/messages")
async def anthropic_messages(
    request: Request,
    authorization: Optional[str] = Header(default=None),
    x_api_key: Optional[str] = Header(default=None, alias="x-api-key"),
    anthropic_version: Optional[str] = Header(default=None, alias="anthropic-version"),
):
    """Anthropic Messages 协议兼容端点（支持 Claude Code CLI / Cline 等工具原生接入）。"""
    try:
        _check_auth(authorization, x_api_key)
    except HTTPException as e:
        return JSONResponse(
            status_code=e.status_code,
            content={"type": "error", "error": {"type": "authentication_error", "message": "invalid api key"}},
        )
    cred = _cred()

    body_bytes = await request.body()
    if len(body_bytes) > MAX_BODY_BYTES:
        return JSONResponse(
            status_code=413,
            content={
                "type": "error",
                "error": {
                    "type": "invalid_request_error",
                    "message": f"request body size ({len(body_bytes)} bytes) exceeds limit of {MAX_BODY_BYTES} bytes ({MAX_BODY_MB:g} MB)",
                },
            },
        )
    try:
        raw_body = json.loads(body_bytes)
    except Exception as e:
        return JSONResponse(
            status_code=400,
            content={"type": "error", "error": {"type": "invalid_request_error", "message": f"bad json: {e}"}},
        )
    if not isinstance(raw_body, dict):
        return JSONResponse(
            status_code=400,
            content={"type": "error", "error": {"type": "invalid_request_error", "message": "request body must be a JSON object"}},
        )

    _snap_context("/v1/messages", raw_body)
    if translate_anthropic_request is None or translate_openai_response_to_anthropic is None:
        return JSONResponse(
            status_code=500,
            content={"type": "error", "error": {"type": "api_error", "message": "anthropic_compat module not available"}},
        )

    try:
        payload = translate_anthropic_request(raw_body)
    except Exception as e:
        return JSONResponse(
            status_code=400,
            content={"type": "error", "error": {"type": "invalid_request_error", "message": str(e)}},
        )

    client_wants_stream = bool(payload.get("stream"))
    model_name = _normalize_model_name(payload.get("model"))
    mapped_model = MODEL_MAP.get(model_name, model_name)

    body = {k: payload[k] for k in PASSTHROUGH_BODY_KEYS if k in payload}
    if body.get("tools"):
        body["tools"] = _harden_tools_schema(body["tools"])
    body["model"] = _normalize_model_name(body.get("model"))
    if "messages" in body:
        body["messages"] = await _inline_remote_images(body["messages"])
        if strip_anthropic_sidecar is not None:
            body["messages"] = strip_anthropic_sidecar(body["messages"])
    body["stream"] = True
    if "stream_options" not in body:
        body["stream_options"] = {"include_usage": True}

    if CONFIG.get("desensitize"):
        body = desensitize_body(body, roles=("system", "assistant"))

    body["model"] = mapped_model

    # DeepSeek 思维链开关注入与多轮 reasoning_content 一致性回填（防 11133 与思维链丢失）
    body = inject_thinking(body)
    body = backfill_reasoning_content(body)

    # 快速模式（Fast Mode / service_tier 支持）：仅 priority 与 fast 触发；auto 保持系统自动选择语义
    is_fast_mode = (
        (payload.get("service_tier") in ("priority", "fast"))
        or (payload.get("speed") == "fast")
        or (payload.get("fast_mode") is True)
        or (raw_body.get("speed") == "fast")
    )
    if is_fast_mode and mapped_model in ("auto", "default", "default-model"):
        mapped_model = "fast-model"
        body["model"] = mapped_model

    _apply_custom_model_settings(body, model_name, mapped_model)

    rid = os.urandom(4).hex()
    fast_tag = " | ⚡fast_mode" if is_fast_mode else ""
    _log(f"[{rid}] ▶ ANTHROPIC /v1/messages {model_name}{fast_tag} | stream={client_wants_stream}")

    rotator = _get_rotator()
    req_account = request.headers.get("x-workbuddy-account")
    req_strategy = request.headers.get("x-workbuddy-strategy")
    override_uid, override_strat = (
        rotator.resolve_header_overrides(model_name, req_account, req_strategy)
        if rotator
        else (None, None)
    )
    uid, headers = await asyncio.to_thread(
        _select_account_sync, rotator, cred, model_name, override_uid, override_strat
    )
    if not headers:
        return _all_cooldown_response("anthropic", model_name)
    active_hdr = {"X-WorkBuddy-Active-Account": uid} if uid else {}
    url = _upstream_url(UPSTREAM_CHAT_PATH, headers)
    t0 = time.time()

    _pacer = _get_pacer()
    pacer_ctx = _pacer.acquire(model_name) if _pacer else None

    if client_wants_stream:
        resp = None

        def _sync_stream_hdr(new_uid: str):
            if resp and new_uid:
                resp.raw_headers = [
                    (k, v) for k, v in resp.raw_headers if k.lower() != b"x-workbuddy-active-account"
                ] + [(b"x-workbuddy-active-account", new_uid.encode("utf-8"))]

        async def _anthropic_stream_gen():
            translator = AnthropicStreamTranslator(model=raw_body.get("model", model_name))
            upstream_gen = _stream_upstream(url, headers, body, model_name, t0, rid, rotator=rotator, uid=uid, requested_model=model_name, on_account_switched=_sync_stream_hdr)
            buf = ""
            stream_entered = False
            try:
                if pacer_ctx:
                    await pacer_ctx.__aenter__()
                stream_entered = True
                async for chunk in upstream_gen:
                    text = chunk.decode("utf-8", "replace") if isinstance(chunk, bytes) else str(chunk)
                    buf += text
                    lines = buf.split("\n")
                    buf = lines.pop()
                    for line in lines:
                        ln = line.strip()
                        if ln:
                            if ln.startswith(":"):
                                yield (ln + "\n\n").encode("utf-8")
                                continue
                            for ev in translator.feed_line(ln):
                                yield ev.encode("utf-8")
                if buf.strip():
                    tail_ln = buf.strip()
                    if tail_ln.startswith(":"):
                        yield (tail_ln + "\n\n").encode("utf-8")
                    else:
                        for ev in translator.feed_line(tail_ln):
                            yield ev.encode("utf-8")
                for ev in translator.finalize():
                    yield ev.encode("utf-8")
            finally:
                if uid and not stream_entered:
                    _release_probe(uid, model_name)
                if hasattr(upstream_gen, "aclose"):
                    try:
                        await upstream_gen.aclose()
                    except Exception:
                        pass
                if pacer_ctx:
                    await pacer_ctx.__aexit__(None, None, None)

        resp = DeferredHeaderStreamingResponse(
            _anthropic_stream_gen(),
            media_type="text/event-stream",
            headers={"Cache-Control": "no-cache", "X-Accel-Buffering": "no", **active_hdr},
        )
        return resp

    # 非流式
    probe_uid = uid
    retry_budget = rotator.get_retry_budget(model_name)
    max_attempts = retry_budget + 1
    blank_retries = 0
    fallback_tried = False
    auth_refresh_tried = False
    actual_model = body["model"]
    fallback_reason = None
    collected = None
    ttft_ms = None

    try:
        for attempt in range(max_attempts):
            # 换号后按新账号的区域重算主机（池内可能同时有国内版与国际版账号）
            url = _upstream_url(UPSTREAM_CHAT_PATH, headers)
            _ensure_intl_system(body, headers)
            try:
                async with (pacer_ctx if pacer_ctx else nullcontext()):
                    async with _shared_client_ctx(timeout=_SHARED_TIMEOUT_DEFAULT) as c:
                        async with c.stream("POST", url, headers=headers, json=body) as r:
                            if r.status_code != 200:
                                raw = await r.aread()
                                err_str = raw.decode('utf-8', 'replace')
                                _log(f"[{rid}] ✗ HTTP {r.status_code} | {model_name} | {_truncate(err_str, 200)}")
                                if r.status_code == 401 and not auth_refresh_tried and attempt < max_attempts - 1:
                                    auth_refresh_tried = True
                                    refreshed_hdrs = await _async_recover_session_on_401(cred, uid, rid)
                                    if refreshed_hdrs:
                                        headers = refreshed_hdrs
                                        continue
                                if _is_content_policy_violation(r.status_code, err_str):
                                    _log(f"[{rid}] ⚠️ 上游内容安全审核拦截 (11140)，不切号直接返回客户端")
                                    _record_usage(actual_model, False, t0, error="HTTP 400 (11140 content rejected)",
                                                  requested_model=model_name, fallback_reason=fallback_reason)
                                    return JSONResponse(
                                        status_code=400,
                                        content={"type": "error", "error": {"type": "invalid_request_error", "message": "上游内容安全审核未通过 (11140)，请调整提示词后重试"}},
                                    )
                                _record_rate_limit(model_name, err_str, uid=uid, status_code=r.status_code)
                                if not fallback_tried and _is_unauthorized_model_error(r.status_code, err_str) and body.get("model") in GPT_FALLBACK_MAP:
                                    fallback_tried = True
                                    fb = GPT_FALLBACK_MAP[body["model"]]
                                    fallback_reason = "11102 unauthorized"
                                    actual_model = fb
                                    _mark_model_unavailable(body["model"], uid=uid)  # 运行时学习
                                    _record_fallback_event(model_name, actual_model, fallback_reason)  # 降级感知
                                    _log(f"[{rid}] ⚠️ 原请求模型 {model_name} (映射: {body['model']}) 上游未授权 (11102)，平滑降级至实际模型 {actual_model} 重试 (原因: {fallback_reason})")
                                    body["model"] = fb
                                    continue
                                elif _is_unauthorized_model_error(r.status_code, err_str):
                                    # 11102 且不在降级映射表：无降级可走，但**必须记账**。降级分支内的记账只覆盖
                                    # GPT_FALLBACK_MAP 的 7 个模型；其余（实测 gemini-3.5-flash 无海外授权、
                                    # deepseek-v4.1-flash-sg 上游无此 id）此前直接落到错误返回、从不记账，于是
                                    # model_list_mode=available 的清单会继续把它标成 available —— 清单里看得见、
                                    # 点了就 400（踩雷不记账）。此处只记账，**不**引入静默降级（语义另议）。
                                    _mark_model_unavailable(body.get("model") or model_name, uid=uid)
                                if attempt < max_attempts - 1:
                                    failover = _call_failover(rotator, uid, model_name, r.status_code, err_str, attempt=attempt)
                                    if failover:
                                        uid, headers = failover
                                        await _failover_jitter(rid)
                                        continue
                                _record_usage(actual_model, False, t0, error=f"HTTP {r.status_code}",
                                              requested_model=model_name, fallback_reason=fallback_reason)
                                return JSONResponse(status_code=r.status_code, content=_anthropic_error_body(raw, r.status_code))
                            collected, ttft_ms = await _collect_stream(r, t0)
                            if _should_retry_nonstream_tool_calls(collected, attempt, max_attempts, rid):
                                collected = None
                                ttft_ms = None
                                await _failover_jitter(rid)
                                continue
                            # 空拒答（上游抽样误伤）：同账号重试，绝不切号
                            if _is_blank_refusal(collected) and blank_retries < _BLANK_REFUSAL_MAX_RETRIES and attempt + 1 < max_attempts:
                                blank_retries += 1
                                _log(f"[{rid}] ⚠️ 上游抽样空拒答 (finish={collected['choices'][0].get('finish_reason')}, "
                                     f"tokens=0, 正文仅拒答文案)，同账号重试 "
                                     f"({blank_retries}/{_BLANK_REFUSAL_MAX_RETRIES})...")
                                collected = None
                                ttft_ms = None
                                await _failover_jitter(rid)
                                continue
                            break
            except HTTPException:
                raise
            except httpx.HTTPError as e:
                err_payload = getattr(e, "raw", None) or str(e)
                if isinstance(e, UpstreamInBandError) and _is_content_policy_violation(200, err_payload):
                    _log(f"[{rid}] ⚠️ 上游带内内容安全审核拦截 (11140)，不切号直接返回客户端")
                    _record_usage(actual_model, False, t0, error="HTTP 400 (11140 content rejected)",
                                  requested_model=model_name, fallback_reason=fallback_reason)
                    return JSONResponse(
                        status_code=400,
                        content={"type": "error", "error": {"type": "invalid_request_error", "message": "上游内容安全审核未通过 (11140)，请调整提示词后重试"}},
                    )
                err_status = 200 if isinstance(e, UpstreamInBandError) else 502
                failover_attempted = bool(rotator and attempt < max_attempts - 1)
                if failover_attempted:
                    failover = _call_failover(rotator, uid, model_name, err_status, err_payload, attempt=attempt)
                    if failover:
                        uid, headers = failover
                        await _failover_jitter(rid)
                        continue
                if isinstance(e, UpstreamInBandError):
                    _record_inband_penalty(rotator, uid, model_name, err_payload, failover_attempted)
                _log(f"[{rid}] ✗ 网络错误 | {model_name} | {e}")
                _record_usage(actual_model, False, t0, error=f"upstream error: {e}",
                              requested_model=model_name, fallback_reason=fallback_reason)
                return JSONResponse(
                    status_code=502,
                    content={"type": "error", "error": {"type": "api_error", "message": f"upstream error: {e}"}},
                )
            except Exception as e:
                _record_usage(actual_model, False, t0, error=f"{type(e).__name__}: {e}",
                              requested_model=model_name, fallback_reason=fallback_reason)
                raise
    finally:
        if probe_uid:
            _release_probe(probe_uid, model_name)
    if collected is None:
        return JSONResponse(
            status_code=502,
            content={"type": "error", "error": {"type": "api_error", "message": "failed to collect upstream response"}},
        )

    _log_finish(model_name, t0, collected, rid, actual_model=actual_model, fallback_reason=fallback_reason)
    _mark_model_available(body["model"], uid=uid)  # 实际成功模型，含 fallback
    _u = collected.get("usage") or {}
    _cr, _cw = _usage_cache_counts(_u)
    _record_usage(actual_model, True, t0,
                  input_tokens=_u.get("prompt_tokens"),
                  output_tokens=_u.get("completion_tokens"),
                  ttft_ms=ttft_ms,
                  requested_model=model_name,
                  fallback_reason=fallback_reason,
                  cache_read_tokens=_cr, cache_write_tokens=_cw,
                  snapshot_resp=_snapshot_excerpt(collected))

    if uid:
        _clear_account_cooldown(uid, model_name, req_start_ms=t0 * 1000)
    anthropic_resp = translate_openai_response_to_anthropic(collected)
    if "model" in raw_body:
        anthropic_resp["model"] = raw_body["model"]
    resp_headers = {"X-WorkBuddy-Active-Account": uid} if uid else {}
    if actual_model != model_name:
        resp_headers["X-Actual-Model"] = actual_model
        resp_headers["X-Requested-Model"] = model_name
        resp_headers["X-Fallback-Reason"] = fallback_reason or "11102 unauthorized"
    return JSONResponse(content=anthropic_resp, headers=resp_headers or None)


@app.post("/v1/responses")
async def openai_responses(
    request: Request,
    authorization: Optional[str] = Header(default=None),
    x_api_key: Optional[str] = Header(default=None, alias="X-Api-Key"),
):
    """OpenAI Responses API 协议端点（原生支持 Codex CLI 等 Agent）。"""
    _check_auth(authorization, x_api_key)
    cred = _cred()

    body_bytes = await request.body()
    if len(body_bytes) > MAX_BODY_BYTES:
        raise HTTPException(
            status_code=413,
            detail={
                "error": {
                    "message": f"request body size ({len(body_bytes)} bytes) exceeds limit of {MAX_BODY_BYTES} bytes ({MAX_BODY_MB:g} MB)",
                    "type": "invalid_request_error",
                    "code": "request_body_too_large",
                }
            },
        )
    try:
        raw_body = json.loads(body_bytes)
    except Exception as e:
        raise HTTPException(status_code=400, detail={"error": {"message": f"bad json: {e}", "type": "invalid_request_error"}})
    if not isinstance(raw_body, dict):
        raise HTTPException(status_code=400, detail={"error": {"message": "request body must be a JSON object", "type": "invalid_request_error"}})

    _snap_context("/v1/responses", raw_body)
    if responses_request_to_chat is None or ResponsesStreamConverter is None:
        raise HTTPException(status_code=500, detail={"error": {"message": "responses_compat module not available", "type": "api_error"}})

    try:
        chat_payload = responses_request_to_chat(raw_body)
    except Exception as e:
        # 特别捕获 previous_response_not_found 语义异常，返回 OpenAI 官方规范的 400 JSONResponse（不带 FastAPI detail 包裹）
        if type(e).__name__ == "PreviousResponseNotFoundError":
            resp_id = getattr(e, "response_id", "unknown")
            return JSONResponse(
                status_code=400,
                content={
                    "error": {
                        "message": f"Previous response with id '{resp_id}' was not found in the local response store. Start a new response chain, or resend the full conversation/input with previous_response_id omitted.",
                        "type": "invalid_request_error",
                        "code": "previous_response_not_found",
                        "param": "previous_response_id",
                    }
                },
            )
        raise HTTPException(status_code=400, detail={"error": {"message": f"invalid responses request: {e}", "type": "invalid_request_error"}})

    # Codex CLI 长上下文最小语义闭包投影压缩（默认 safe/off 保持语义完整；支持 header/body/config 显式开启）
    header_opt = request.headers.get("x-optimize-context", "").lower() in ("1", "true", "yes")
    body_opt = raw_body.get("optimize_context")
    should_optimize = body_opt if isinstance(body_opt, bool) else (header_opt or CONFIG.get("optimize_context", False))
    if should_optimize and project_responses_chat_body:
        chat_payload, proj_stats = project_responses_chat_body(chat_payload)
        if proj_stats.get("aggressive"):
            _log(f"✂️ [Codex投影压缩] 原消息 {proj_stats.get('original_messages')}条({proj_stats.get('original_message_chars')}字) → 投影后 {proj_stats.get('projected_messages')}条({proj_stats.get('projected_message_chars')}字), 剥离模板 {proj_stats.get('dropped_harness_messages')}条")

    client_wants_stream = bool(raw_body.get("stream", True))
    body = {k: chat_payload[k] for k in PASSTHROUGH_BODY_KEYS if k in chat_payload}
    if body.get("tools"):
        body["tools"] = _harden_tools_schema(body["tools"])
    body["model"] = _normalize_model_name(body.get("model"))
    if "messages" in body:
        body["messages"] = await _inline_remote_images(body["messages"])
    body["stream"] = True
    if "stream_options" not in body:
        body["stream_options"] = {"include_usage": True}

    if CONFIG.get("desensitize"):
        body = desensitize_body(body, roles=("system", "assistant"))

    model_name = _normalize_model_name(raw_body.get("model"))
    mapped_model = MODEL_MAP.get(model_name, model_name)
    body["model"] = mapped_model

    # DeepSeek 思维链开关注入与多轮 reasoning_content 一致性回填（防 11133 与思维链丢失）
    body = inject_thinking(body)
    body = backfill_reasoning_content(body)
    _apply_custom_model_settings(body, model_name, mapped_model)

    rid = os.urandom(4).hex()
    _log(f"[{rid}] ▶ RESPONSES /v1/responses {model_name} | stream={client_wants_stream}")

    rotator = _get_rotator()
    req_account = request.headers.get("x-workbuddy-account")
    req_strategy = request.headers.get("x-workbuddy-strategy")
    override_uid, override_strat = (
        rotator.resolve_header_overrides(model_name, req_account, req_strategy)
        if rotator
        else (None, None)
    )
    uid, headers = await asyncio.to_thread(
        _select_account_sync, rotator, cred, model_name, override_uid, override_strat
    )
    if not headers:
        return _all_cooldown_response("openai", model_name)
    active_hdr = {"X-WorkBuddy-Active-Account": uid} if uid else {}

    url = _upstream_url(UPSTREAM_CHAT_PATH, headers)
    t0 = time.time()

    _pacer = _get_pacer()
    pacer_ctx = _pacer.acquire(model_name) if _pacer else None

    if client_wants_stream:
        resp = None

        def _sync_stream_hdr(new_uid: str):
            if resp and new_uid:
                resp.raw_headers = [
                    (k, v) for k, v in resp.raw_headers if k.lower() != b"x-workbuddy-active-account"
                ] + [(b"x-workbuddy-active-account", new_uid.encode("utf-8"))]

        async def _responses_stream_generator():
            upstream_gen = _stream_upstream(url, headers, body, model_name, t0, rid, rotator=rotator, uid=uid, requested_model=model_name, on_account_switched=_sync_stream_hdr)
            stream_entered = False
            try:
                if pacer_ctx:
                    await pacer_ctx.__aenter__()
                converter_inst = ResponsesStreamConverter(model=mapped_model)
                buf = ""
                stream_entered = True
                async for chunk in upstream_gen:
                    try:
                        text = chunk.decode("utf-8", errors="replace") if isinstance(chunk, bytes) else str(chunk)
                        buf += text
                        lines = buf.split("\n")
                        buf = lines.pop()
                        for line in lines:
                            line_s = line.strip()
                            if not line_s or not line_s.startswith("data:"):
                                continue
                            data_part = line_s[5:].strip()
                            if data_part == "[DONE]":
                                continue
                            try:
                                chunk_json = json.loads(data_part)
                                res_sse = converter_inst.feed_chunk(chunk_json)
                                if res_sse:
                                    yield res_sse.encode("utf-8")
                            except Exception as e:
                                # P0-2：chunk 静默丢弃曾导致回答缺字且无任何日志，至少记 debug
                                _log(f"[{rid}] responses 流式：chunk 转换失败已跳过: {type(e).__name__}: {e}", level="debug")
                    except Exception as e:
                        _log(f"[{rid}] responses 流式：chunk 处理异常已跳过: {type(e).__name__}: {e}", level="debug")
                if buf.strip():
                    line_s = buf.strip()
                    if line_s.startswith("data:"):
                        data_part = line_s[5:].strip()
                        if data_part != "[DONE]":
                            try:
                                chunk_json = json.loads(data_part)
                                res_sse = converter_inst.feed_chunk(chunk_json)
                                if res_sse:
                                    yield res_sse.encode("utf-8")
                            except Exception as e:
                                _log(f"[{rid}] responses 流式：尾部 chunk 转换失败已跳过: {type(e).__name__}: {e}", level="debug")
                finish_sse = converter_inst.finish()
                if finish_sse:
                    yield finish_sse.encode("utf-8")
                # 只有在流正常成功（非 failed、非截断）时，才允许写入 previous_response_id 历史缓存
                if (
                    cache_response_messages
                    and hasattr(converter_inst, "resp_id")
                    and not getattr(converter_inst, "_failed", False)
                ):
                    cached_msgs = list(body.get("messages") or [])
                    asst_msg = converter_inst.build_assistant_message()
                    cached_msgs.append(asst_msg)
                    cache_response_messages(converter_inst.resp_id, cached_msgs)
            finally:
                if uid and not stream_entered:
                    _release_probe(uid, model_name)
                if hasattr(upstream_gen, "aclose"):
                    try:
                        await upstream_gen.aclose()
                    except Exception:
                        pass
                if pacer_ctx:
                    await pacer_ctx.__aexit__(None, None, None)

        resp = DeferredHeaderStreamingResponse(_responses_stream_generator(), media_type="text/event-stream", headers=active_hdr)
        return resp

    probe_uid = uid
    retry_budget = rotator.get_retry_budget(model_name) if rotator else 1
    max_attempts = retry_budget + 1
    blank_retries = 0
    fallback_tried = False
    auth_refresh_tried = False
    actual_model = body["model"]
    fallback_reason = None
    collected = None
    ttft_ms = None

    try:
        for attempt in range(max_attempts):
            # 换号后按新账号的区域重算主机（池内可能同时有国内版与国际版账号）
            url = _upstream_url(UPSTREAM_CHAT_PATH, headers)
            _ensure_intl_system(body, headers)
            try:
                async with (pacer_ctx if pacer_ctx else nullcontext()):
                    async with _shared_client_ctx(timeout=_SHARED_TIMEOUT_DEFAULT) as c:
                        async with c.stream("POST", url, headers=headers, json=body) as r:
                            if r.status_code != 200:
                                raw = await r.aread()
                                err_str = raw.decode("utf-8", "replace")
                                _log(f"[{rid}] ✗ HTTP {r.status_code} | {model_name} | {_truncate(err_str, 200)}")
                                if r.status_code == 401 and not auth_refresh_tried and attempt < max_attempts - 1:
                                    auth_refresh_tried = True
                                    refreshed_hdrs = await _async_recover_session_on_401(cred, uid, rid)
                                    if refreshed_hdrs:
                                        headers = refreshed_hdrs
                                        continue
                                if _is_content_policy_violation(r.status_code, err_str):
                                    _log(f"[{rid}] ⚠️ 上游内容安全审核拦截 (11140)，不切号直接返回客户端")
                                    _record_usage(actual_model, False, t0, error="HTTP 400 (11140 content rejected)",
                                                  requested_model=model_name, fallback_reason=fallback_reason)
                                    return JSONResponse(status_code=400, content=_safe_err_raw(raw, r.status_code))
                                _record_rate_limit(model_name, err_str, uid=uid, status_code=r.status_code)
                                if not fallback_tried and _is_unauthorized_model_error(r.status_code, err_str) and body.get("model") in GPT_FALLBACK_MAP:
                                    fallback_tried = True
                                    fb = GPT_FALLBACK_MAP[body["model"]]
                                    fallback_reason = "11102 unauthorized"
                                    actual_model = fb
                                    _mark_model_unavailable(body["model"], uid=uid)
                                    _record_fallback_event(model_name, actual_model, fallback_reason)
                                    body["model"] = fb
                                    continue
                                elif _is_unauthorized_model_error(r.status_code, err_str):
                                    # 11102 且不在降级映射表：无降级可走，但**必须记账**。降级分支内的记账只覆盖
                                    # GPT_FALLBACK_MAP 的 7 个模型；其余（实测 gemini-3.5-flash 无海外授权、
                                    # deepseek-v4.1-flash-sg 上游无此 id）此前直接落到错误返回、从不记账，于是
                                    # model_list_mode=available 的清单会继续把它标成 available —— 清单里看得见、
                                    # 点了就 400（踩雷不记账）。此处只记账，**不**引入静默降级（语义另议）。
                                    _mark_model_unavailable(body.get("model") or model_name, uid=uid)
                                if attempt < max_attempts - 1 and rotator:
                                    failover = _call_failover(rotator, uid, model_name, r.status_code, err_str, attempt=attempt)
                                    if failover:
                                        uid, headers = failover
                                        await _failover_jitter(rid)
                                        continue
                                # 不可重试：按 OpenAI 协议形状返回，且不再回到循环（确定性 4xx 重发只会白烧上游额度）
                                _record_usage(actual_model, False, t0, error=f"HTTP {r.status_code}", requested_model=model_name, fallback_reason=fallback_reason)
                                return JSONResponse(status_code=r.status_code, content=_openai_error_body(raw, r.status_code))
                            collected, ttft_ms = await _collect_stream(r, t0)
                            if _should_retry_nonstream_tool_calls(collected, attempt, max_attempts, rid):
                                collected = None
                                ttft_ms = None
                                await _failover_jitter(rid)
                                continue
                            # 空拒答（上游抽样误伤）：同账号重试，绝不切号
                            if _is_blank_refusal(collected) and blank_retries < _BLANK_REFUSAL_MAX_RETRIES and attempt + 1 < max_attempts:
                                blank_retries += 1
                                _log(f"[{rid}] ⚠️ 上游抽样空拒答 (finish={collected['choices'][0].get('finish_reason')}, "
                                     f"tokens=0, 正文仅拒答文案)，同账号重试 "
                                     f"({blank_retries}/{_BLANK_REFUSAL_MAX_RETRIES})...")
                                collected = None
                                ttft_ms = None
                                await _failover_jitter(rid)
                                continue
                            break
            except HTTPException as e:
                _record_usage(actual_model, False, t0, error=f"HTTP {e.status_code}", requested_model=model_name, fallback_reason=fallback_reason)
                raise
            except httpx.HTTPError as e:
                err_payload = getattr(e, "raw", None) or str(e)
                if isinstance(e, UpstreamInBandError) and _is_content_policy_violation(200, err_payload):
                    _log(f"[{rid}] ⚠️ 上游带内内容安全审核拦截 (11140)，不切号直接返回客户端")
                    _record_usage(actual_model, False, t0, error="HTTP 400 (11140 content rejected)", requested_model=model_name, fallback_reason=fallback_reason)
                    return JSONResponse(status_code=400, content=_safe_err_raw(err_payload.encode("utf-8", "replace"), 400))
                err_status = 200 if isinstance(e, UpstreamInBandError) else 502
                failover_attempted = bool(rotator and attempt < max_attempts - 1)
                if failover_attempted:
                    failover = _call_failover(rotator, uid, model_name, err_status, err_payload, attempt=attempt)
                    if failover:
                        uid, headers = failover
                        await _failover_jitter(rid)
                        continue
                if isinstance(e, UpstreamInBandError):
                    _record_inband_penalty(rotator, uid, model_name, err_payload, failover_attempted)
                _record_usage(actual_model, False, t0, error=f"upstream error: {e}", requested_model=model_name, fallback_reason=fallback_reason)
                raise HTTPException(status_code=502, detail={"error": {"message": f"upstream error: {e}", "type": "api_error"}})
    finally:
        if probe_uid:
            _release_probe(probe_uid, model_name)
    if collected is None:
        raise HTTPException(status_code=502, detail={"error": {"message": "failed to collect upstream response", "type": "upstream_error"}})

    _log_finish(model_name, t0, collected, rid, actual_model=actual_model, fallback_reason=fallback_reason)
    if collected is not None:
        _mark_model_available(body["model"], uid=uid)
    if uid:
        _clear_account_cooldown(uid, model_name, req_start_ms=t0 * 1000)
    _u = collected.get("usage") or {}
    _cr, _cw = _usage_cache_counts(_u)
    _record_usage(actual_model, True, t0, input_tokens=_u.get("prompt_tokens"), output_tokens=_u.get("completion_tokens"), ttft_ms=ttft_ms, requested_model=model_name, fallback_reason=fallback_reason, cache_read_tokens=_cr, cache_write_tokens=_cw, snapshot_resp=_snapshot_excerpt(collected))

    responses_obj = chat_response_to_responses(collected, model=model_name)
    if cache_response_messages and isinstance(responses_obj, dict):
        resp_id = responses_obj.get("id")
        out_msg = (collected.get("choices") or [{}])[0].get("message") or {}
        curr_history = list(body.get("messages") or [])
        if out_msg:
            curr_history.append(out_msg)
        cache_response_messages(resp_id, curr_history)
    final_hdr = {"X-WorkBuddy-Active-Account": uid} if uid else None
    return JSONResponse(content=responses_obj, headers=final_hdr)


def _last_user_text(messages: list) -> str:
    """取最后一条 user 消息的文本，用于日志预览。"""
    for m in reversed(messages):
        if m.get("role") != "user":
            continue
        content = m.get("content", "")
        if isinstance(content, list):
            for blk in content:
                if isinstance(blk, dict) and blk.get("type") == "text":
                    return str(blk.get("text", ""))
            return ""
        return str(content)
    return ""


def _log_finish(model_name: str, t0: float, result: dict, rid: str = "", *,
                actual_model: str | None = None, fallback_reason: str | None = None):
    """记录一次完成的请求：耗时 / finish_reason / usage / 工具调用 / 审核拦截 + 完整响应。"""
    elapsed = time.time() - t0
    prefix = f"[{rid}] " if rid else ""
    choice = (result.get("choices") or [{}])[0]
    finish = choice.get("finish_reason")
    msg = choice.get("message") or {}
    tcs = msg.get("tool_calls") or []
    usage = result.get("usage") or {}
    tag = ""
    if _normalize_finish_reason(finish) == _FINISH_CONTENT_FILTER:
        tag = " ⚠️内容审核拦截"
    tc_names = [t.get("function", {}).get("name") for t in tcs]
    model_disp = model_name
    if actual_model and actual_model != model_name:
        model_disp = f"{model_name} (actual: {actual_model}, fallback: {fallback_reason or '11102 unauthorized'})"
    _log(f"{prefix}◀ RESPONSE {model_disp} | {elapsed:.1f}s | finish={finish}{tag}"
         + (f" | tool_calls={tc_names}" if tc_names else "")
         + f" | tokens={usage.get('total_tokens', '?')}")
    # 完整响应体
    _log_payload(f"{prefix}── RESPONSE BODY ──\n{json.dumps(result, ensure_ascii=False, indent=2)}")


def _resolve_tool_slot_key(slots: dict[int, Any], tc: dict) -> int:
    """为流式 tool_call 分片解析槽位 index：显式 index 优先；缺失 index 时按 call id 归并或新开槽位。"""
    if isinstance(tc, dict) and tc.get("index") is not None:
        return _tool_call_index(tc.get("index"))
    tc_id = tc.get("id") if isinstance(tc, dict) else None
    if tc_id:
        for k, slot in slots.items():
            if isinstance(slot, dict) and slot.get("id") == tc_id:
                return int(k)
        return (max(int(k) for k in slots) + 1) if slots else 0
    return max(int(k) for k in slots) if slots else 0


def _tool_call_index(value: Any) -> int:
    """把流式 tool_call 的 `index` 归一为 int。

    ⚠️ 上游（与部分客户端回传）会用**字符串**或**缺失**形态下发 index。旧实现直接把它
    当 dict key 再 `sorted()`，后果有二，均已实测复现：
      ① 混类型（`"0"` 与 `0` 同现）→ `TypeError: '<' not supported between instances
         of 'int' and 'str'` → 非流式路径直接 500/502；
      ② 全字符串键（`"2"`, `"10"`, `"1"`）→ 字典序排成 1,10,2 → ≥10 个并行工具调用
         顺序错乱，客户端拿到错位的工具结果。
    非数字/负值一律回落到 0（与上游容错口径一致）：宁可合并到首槽，也不能崩。
    """
    if isinstance(value, bool):
        return 0
    if isinstance(value, int):
        return value if value >= 0 else 0
    if isinstance(value, float):
        return int(value) if value >= 0 else 0
    if isinstance(value, str):
        try:
            n = int(value.strip())
            return n if n >= 0 else 0
        except (TypeError, ValueError):
            return 0
    return 0


def _extract_sse_error_frame(obj: Any) -> Optional[str]:
    """识别 HTTP 200 SSE 流里的内嵌错误帧并返回紧凑 JSON 字符串；正常数据帧返回 None。

    仅当帧不含有效 choices 时判定：
      1. 标准 ``{"error": {...}}`` 错误帧；
      2. 顶层业务信封 ``{"code": <非零>, "msg"/"message"/"displayMsg": ...}``。
    携带 choices 的数据帧与纯 usage 帧（无 error 且无非零 code）一律返回 None。
    """
    if not isinstance(obj, dict) or obj.get("choices"):
        return None
    if isinstance(obj.get("error"), dict):
        return json.dumps(obj, ensure_ascii=False, separators=(",", ":"))
    code = obj.get("code")
    if code is not None and not isinstance(code, bool) and str(code).strip() not in ("", "0"):
        if any(k in obj for k in ("msg", "message", "displayMsg")) or _authoritative_code(obj) is not None:
            return json.dumps(obj, ensure_ascii=False, separators=(",", ":"))
    return None


def _record_inband_penalty(
    rotator,
    uid: str,
    model_name: str,
    err_payload: str,
    failover_attempted: bool,
) -> None:
    """对 HTTP 200 内嵌错误帧记账：内容审核不动账号；风控/限流/额度耗尽即使 mode=off 也留冷却记录。"""
    if _is_content_policy_violation(200, err_payload):
        return
    if _is_account_restriction(200, err_payload):
        if not failover_attempted:
            if uid:
                _record_account_restriction(uid, model_name, err_payload)
            if rotator:
                realm, healthy, known_realms = _restriction_scope_for_accounts(
                    rotator.get_all_accounts(), uid, model=model_name
                )
                _note_account_restriction(uid, realm, realm_pool_size=healthy, known_realms=known_realms)
        return
    _record_rate_limit(model_name, err_payload, uid=uid, status_code=200)


async def _collect_stream(response: httpx.Response, t0: float = 0.0) -> tuple[dict, int | None]:
    """消费后端的 OpenAI SSE 流，聚合成单个非流式 chat.completion 对象。

    合并所有 chunk 的 delta（content / reasoning_content / tool_calls），并取 usage / finish_reason。
    返回 (聚合结果, ttft_ms)：ttft_ms 为首个含内容或推理 delta 到达时刻距 t0 的毫秒数
    （t0 为 0 或全程无内容时为 None），供用量统计复用。

    上游偶发以「HTTP 200 + 普通 JSON 正文（无 `data:` 前缀）」回包；见 `_parse_non_sse_body`。
    """
    content_parts: list[str] = []
    reasoning_parts: list[str] = []
    ttft_ms: int | None = None
    # tool_calls: index -> {id, name, arguments(分片拼接)}
    tool_calls: dict[int, dict] = {}
    model: str | None = None
    finish_reason: str | None = None
    usage: dict | None = None
    frame_err_raw: str | None = None
    # 非 SSE 探测缓冲：仅在「尚未见到任何 `data:` 行」时累积，见到后立即释放，
    # 因此正常流式路径的额外内存开销恒为 0（不会缓存整段长流）。
    saw_sse = False
    probe_lines: list[str] = []
    probe_len = 0

    async for line in response.aiter_lines():
        line = line.strip()
        if not line or not line.startswith("data:"):
            if not saw_sse and probe_len < _NON_SSE_PROBE_MAX_CHARS:
                probe_lines.append(line)
                probe_len += len(line)
            continue
        if not saw_sse:
            saw_sse = True
            probe_lines = []  # 已确认 SSE，释放探测缓冲
        data = line[5:].strip()
        if data == "[DONE]":
            break
        try:
            chunk = json.loads(data)
        except json.JSONDecodeError:
            continue
        if frame_err_raw is None:
            frame_err_raw = _extract_sse_error_frame(chunk)
        model = chunk.get("model") or model
        if chunk.get("usage"):
            usage = chunk["usage"]
        for choice in chunk.get("choices") or []:
            if choice.get("finish_reason"):
                finish_reason = choice["finish_reason"]
            delta = choice.get("delta") or {}
            reasoning = delta.get("reasoning_content") or delta.get("reasoning")
            if reasoning:
                if ttft_ms is None and t0:
                    ttft_ms = int((time.time() - t0) * 1000)
                reasoning_parts.append(reasoning)
            if delta.get("content"):
                if ttft_ms is None and t0:
                    ttft_ms = int((time.time() - t0) * 1000)  # 首个含内容 chunk 即 TTFT
                content_parts.append(delta["content"])
            for tc in delta.get("tool_calls") or []:
                idx = _resolve_tool_slot_key(tool_calls, tc)
                slot = tool_calls.setdefault(idx, {"id": None, "name": None, "arguments": ""})
                if tc.get("id") and not slot.get("id"):
                    slot["id"] = tc["id"]
                fn = tc.get("function") or {}
                if fn.get("name") and not slot.get("name"):
                    slot["name"] = fn["name"]
                if fn.get("arguments"):
                    slot["arguments"] += fn["arguments"]

    tcs = None
    if tool_calls:
        tcs = [
            {"id": v["id"], "type": "function",
             "function": {"name": v["name"], "arguments": v["arguments"]}}
            for _, v in sorted(tool_calls.items())
        ]
        finish_reason = finish_reason or "tool_calls"

    # ── 非 SSE 回退：上游偶发以 HTTP 200 + 普通 JSON 正文（非 SSE）回包 ──
    # 旧行为：整个响应体没有一行以 `data:` 开头 → 所有聚合字段保持默认 → 客户端收到
    # 「200 + 空 content」的假成功，正文与错误信息**双双丢失**（现象是「模型没回答」）。
    # 现在只认完整的 chat.completion 为成功；其余形态由 _parse_non_sse_body 抛
    # UpstreamInBandError，交给上方的 httpx.HTTPError 分支处置（换号 / 记失败 / 协议化错误）。
    if not saw_sse:
        return _parse_non_sse_body("".join(probe_lines), model), ttft_ms

    # 流内 200 错误帧且零实质产出（正文/推理/tool_calls 全空）：不能吞成 UpstreamEmptyStreamError
    # 或伪成功，必须把原错误载荷带回上层走冷却与换号重试；若已有真实产出则保留已交付内容。
    has_deliverables = bool(
        (content_parts and any(content_parts))
        or (reasoning_parts and any(reasoning_parts))
        or tool_calls
    )
    if frame_err_raw is not None and not has_deliverables:
        raise UpstreamInBandError(frame_err_raw, 200)

    # 空流哨兵：见过 SSE 行，但整段没有任何实质内容（只有 [DONE] / 空 delta）→ 抛错。
    # 不这么做就会返回「200 + content:null」的假成功，把上游故障伪装成「模型回答为空」。
    if not _has_stream_payload(content_parts, reasoning_parts, tool_calls, usage, finish_reason):
        raise UpstreamEmptyStreamError(
            f"upstream returned an empty stream (model={model or 'unknown'})")

    message = {"role": "assistant", "content": "".join(content_parts) or None}
    if reasoning_parts:
        message["reasoning_content"] = "".join(reasoning_parts)
    if tcs:
        message["tool_calls"] = tcs
    return {
        "id": "chatcmpl-" + os.urandom(12).hex(),
        "object": "chat.completion",
        "created": int(time.time()),
        "model": model or "unknown",
        "choices": [{"index": 0, "message": message,
                     "finish_reason": finish_reason or "stop"}],
        "usage": usage or {"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0},
    }, ttft_ms


class UpstreamInBandError(httpx.HTTPError):
    """HTTP 200，但正文不是 SSE 而是「错误信封」或网关页。

    继承 httpx.HTTPError 是刻意的：各协议入口已有 `except httpx.HTTPError` 分支，
    自带「换号重试 → 记录失败用量 → 返回协议化错误」的完整处置。这样在带内错误上
    不必新增一套并行逻辑，也不会把它伪装成 200 成功。
    """

    def __init__(self, raw: str, status_code: int = 200):
        self.raw = raw
        self.status_code = status_code
        super().__init__(f"upstream in-band error (HTTP {status_code}): {raw[:400]}")


class UpstreamEmptyStreamError(httpx.HTTPError):
    """HTTP 200 + 合法 SSE，但整段流里**没有任何实质内容**。

    形态：连上后只收到 `[DONE]`（或只有空 delta / 空行），既无 content、无 reasoning、
    无 tool_calls、无 usage、也无 finish_reason。旧行为把它聚合/透传成「200 + 空回答」，
    即把上游故障伪装成「模型回答为空」——调用方据此走重试策略会得到错误结论，
    观测面也看不到任何异常（日志是一行正常 200 成功）。

    ⚠️ 只对「连 finish_reason 都没有」的完全空流触发：若上游明确下发了
    `finish_reason=stop` 而正文为空，那是模型确实没说话，属诚实结果，不在此列
    （避免把合法的空回答误报成故障）。
    """

    def __init__(self, detail: str = "upstream returned an empty stream"):
        super().__init__(detail)


def _has_stream_payload(content_parts, reasoning_parts, tool_calls, usage, finish_reason) -> bool:
    """聚合器/流式路径共用的「这段流是否有实质内容」判据。

    任何一项成立即视为有内容：
      · 正文或推理片段；· tool_calls；· usage 里任一非零 token；· 任何 finish_reason。
    """
    if content_parts and any(content_parts):
        return True
    if reasoning_parts and any(reasoning_parts):
        return True
    if tool_calls:
        return True
    if isinstance(usage, dict):
        for v in usage.values():
            try:
                if v and int(v) > 0:
                    return True
            except (TypeError, ValueError):
                continue
    if finish_reason is not None and str(finish_reason).strip():
        return True
    return False


def _parse_non_sse_body(text: str, model: str | None) -> dict:
    """解析「HTTP 200 但正文不是 SSE」的响应体。

    旧行为（真实缺口）：整个响应体没有一行以 `data:` 开头 → 所有聚合字段保持默认 →
    聚合出一个 content 为 null 的**假成功**，正文与错误信息**双双丢失**，客户端现象是
    「模型没回答」，日志里则是一行正常的 200 成功（无从排查）。

    现在只承认一种成功形态——完整的 chat.completion 对象（上游只是没走流式）。
    其余形态（错误信封 / 网关 HTML 页 / 未知 JSON / 非对象）一律抛
    `UpstreamInBandError`，把原始正文原样带出去：
      · 不会伪装成成功；
      · 会走既有的换号与失败用量记录；
      · 客户端能从错误消息里读到上游到底说了什么。
    """
    snippet = (text or "").strip()
    if not snippet:
        # 空正文同样是异常，不能当成功（现象与「模型没回答」一致）
        raise UpstreamInBandError("(empty body)", 200)
    try:
        data = json.loads(snippet)
    except Exception:
        raise UpstreamInBandError(snippet, 200) from None
    if isinstance(data, dict) and isinstance(data.get("choices"), list) and data["choices"]:
        data.setdefault("model", model or "unknown")
        return data
    raise UpstreamInBandError(snippet, 200)


def _validate_tool_calls(tool_calls: list[dict] | None) -> tuple[bool, str]:
    """校验聚合后的 tool_calls 是否完整无损。返回 (is_valid, error_reason)。"""
    if not tool_calls:
        return True, ""
    for i, tc in enumerate(tool_calls):
        if not isinstance(tc, dict):
            return False, f"tool_calls[{i}] 不是 dict"
        fn = tc.get("function") or {}
        name = fn.get("name")
        if not name or not str(name).strip():
            return False, f"tool_calls[{i}].name 为空或缺失"
        args = fn.get("arguments", "")
        # 腾讯后端流式损坏典型表现：乱码分片导致的残缺 JSON 或非 object JSON
        if args is not None and str(args).strip():
            try:
                parsed_args = json.loads(args)
            except Exception as exc:
                return False, f"tool_calls[{i}].arguments 不是有效 JSON ({exc}): {args[:100]!r}"
            if not isinstance(parsed_args, dict):
                return False, f"tool_calls[{i}].arguments 必须为 JSON object ({type(parsed_args).__name__}): {str(args)[:100]!r}"
    return True, ""


async def _pseudo_stream_response(collected: dict, model_name: str = "?", t0: float = 0.0,
                                  rid: str = "", ttft_ms: int | None = None,
                                  retry_count: int = 0, retry_reason: str | None = None,
                                  actual_model: str | None = None, fallback_reason: str | None = None,
                                  requested_model: str | None = None):
    """将聚合校验后的完整响应转换为标准 OpenAI SSE 流，供客户端消费。"""
    cid = collected.get("id") or ("chatcmpl-" + os.urandom(12).hex())
    created = collected.get("created") or int(time.time())
    model = collected.get("model") or model_name
    choices = collected.get("choices") or []
    choice = choices[0] if choices else {}
    msg = choice.get("message") or {}
    role = msg.get("role", "assistant")
    content = msg.get("content")
    reasoning = msg.get("reasoning_content") or msg.get("reasoning")
    tool_calls = msg.get("tool_calls")
    finish_reason = choice.get("finish_reason") or ("tool_calls" if tool_calls else "stop")
    usage = collected.get("usage")

    chunk_size = 32

    def _chunk(delta: dict) -> bytes:
        """构造一个标准 OpenAI SSE chunk（finish_reason 恒为 None）。"""
        payload = {
            "id": cid, "object": "chat.completion.chunk", "created": created, "model": model,
            "choices": [{"index": 0, "delta": delta, "finish_reason": None}],
        }
        return f"data: {json.dumps(payload, ensure_ascii=False)}\n\n".encode("utf-8")

    # role 只在首个实际下发的 chunk 中出现一次（不管理由是 reasoning/content/tool_calls）
    role_sent = False

    def _with_role(delta: dict) -> dict:
        nonlocal role_sent
        if not role_sent:
            role_sent = True
            return {"role": role, **delta}
        return delta

    # 1. 思考过程（reasoning_content）—— 独立字段下发，绝不并入 content
    if reasoning:
        for j in range(0, len(reasoning), chunk_size):
            yield _chunk(_with_role({"reasoning_content": reasoning[j:j + chunk_size]}))

    # 2. 正文内容（content）—— 与 reasoning / tool_calls 完全独立，不再互斥
    if content:
        for j in range(0, len(content), chunk_size):
            yield _chunk(_with_role({"content": content[j:j + chunk_size]}))

    # 3. 工具调用（tool_calls）—— 首包带出结构，再切片输出 arguments
    if tool_calls:
        for idx, tc in enumerate(tool_calls):
            fn = tc.get("function") or {}
            first_chunk = {
                "id": cid, "object": "chat.completion.chunk", "created": created, "model": model,
                "choices": [{
                    "index": 0,
                    "delta": _with_role({
                        "tool_calls": [{
                            "index": idx,
                            "id": tc.get("id"),
                            "type": tc.get("type", "function"),
                            "function": {"name": fn.get("name"), "arguments": ""},
                        }],
                    }),
                    "finish_reason": None,
                }],
            }
            yield f"data: {json.dumps(first_chunk, ensure_ascii=False)}\n\n".encode("utf-8")

            # 切片输出 arguments，让客户端体验如同原生流式
            raw_args = fn.get("arguments") or ""
            for j in range(0, len(raw_args), chunk_size):
                yield _chunk({"tool_calls": [{"index": idx,
                                              "function": {"arguments": raw_args[j:j + chunk_size]}}]})

    # 4. 尾包：包含 finish_reason 与可选的 usage
    end_chunk = {
        "id": cid, "object": "chat.completion.chunk", "created": created, "model": model,
        "choices": [{"index": 0, "delta": {}, "finish_reason": finish_reason}],
    }
    if usage:
        end_chunk["usage"] = usage
    yield f"data: {json.dumps(end_chunk, ensure_ascii=False)}\n\n".encode("utf-8")
    yield b"data: [DONE]\n\n"

    # 日志与用量统计
    req_m = requested_model or model_name
    _log_finish(req_m, t0, collected, rid, actual_model=actual_model, fallback_reason=fallback_reason)
    _u = usage or {}
    _cr, _cw = _usage_cache_counts(_u)
    _record_usage(actual_model or model_name, True, t0,
                  input_tokens=_u.get("prompt_tokens"),
                  output_tokens=_u.get("completion_tokens"),
                  ttft_ms=ttft_ms,
                  retry_count=retry_count,
                  retry_reason=retry_reason,
                  requested_model=req_m,
                  fallback_reason=fallback_reason,
                  cache_read_tokens=_cr, cache_write_tokens=_cw,
                  snapshot_resp=_snapshot_excerpt(collected))


async def _safe_stream_upstream(url: str, headers: dict, body: dict,
                                model_name: str = "?", t0: float = 0.0, rid: str = "",
                                rotator: Optional[Any] = None, uid: str = "",
                                requested_model: str | None = None,
                                on_account_switched: Optional[Callable[[str], None]] = None):
    """针对带 tools 的流式请求，进行聚合校验与防损坏重试，再伪流式下发。

    解决上游 Issue #3：腾讯后端（copilot.tencent.com）在流式返回 tool_calls 时偶发
    function.name 为空或 arguments 乱码分片，导致 Claude Code / Codex 等 Agent 陷入死循环。
    """
    prefix = f"[{rid}] " if rid else ""
    max_attempts = (rotator.get_retry_budget(model_name) if rotator else 2) + 1
    fallback_tried = False
    auth_refresh_tried = False
    actual_model = body.get("model", model_name)
    fallback_reason = None
    collected = None
    ttft_ms = None
    retry_count = 0
    retry_reason = None
    blank_retries = 0
    curr_uid = uid
    curr_headers = dict(headers)

    for attempt in range(max_attempts):
        url = _resolve_upstream_url(url, curr_headers)
        _ensure_intl_system(body, curr_headers)
        try:
            async with _shared_client_ctx(timeout=_SHARED_TIMEOUT_DEFAULT) as c:
                async with c.stream("POST", url, headers=curr_headers, json=body) as r:
                    if r.status_code != 200:
                        raw = await r.aread()
                        err_str = raw.decode("utf-8", "replace")
                        _log(f"{prefix}✗ HTTP {r.status_code} | {model_name} | {_truncate(err_str,200)}")
                        if r.status_code == 401 and not auth_refresh_tried and attempt < max_attempts - 1:
                            auth_refresh_tried = True
                            refreshed_hdrs = await _async_recover_session_on_401(rotator, curr_uid, rid)
                            if refreshed_hdrs:
                                curr_headers = refreshed_hdrs
                                continue
                        if _is_content_policy_violation(r.status_code, err_str):
                            _log(f"{prefix}⚠️ 上游内容安全审核拦截 (11140)，不切号直接返回客户端流式错误帧")
                            _record_usage(actual_model, False, t0, error="HTTP 400 (11140 content rejected)",
                                          retry_count=retry_count, retry_reason=retry_reason,
                                          requested_model=requested_model or model_name,
                                          fallback_reason=fallback_reason)
                            yield _err_event(raw, 400)
                            return
                        _record_rate_limit(model_name, err_str, uid=curr_uid, status_code=r.status_code)
                        if not fallback_tried and _is_unauthorized_model_error(r.status_code, err_str) and body.get("model") in GPT_FALLBACK_MAP:
                            fallback_tried = True
                            fb = GPT_FALLBACK_MAP[body["model"]]
                            fallback_reason = "11102 unauthorized"
                            actual_model = fb
                            _mark_model_unavailable(body["model"], uid=curr_uid)  # 运行时学习
                            _record_fallback_event(requested_model or model_name, actual_model, fallback_reason)  # 降级感知
                            req_m = requested_model or model_name
                            _log(f"{prefix}⚠️ 原请求模型 {req_m} (映射: {body['model']}) 上游未授权 (11102)，平滑降级至实际模型 {actual_model} 重试 (原因: {fallback_reason})")
                            body["model"] = fb
                            continue
                        elif _is_unauthorized_model_error(r.status_code, err_str):
                            # 11102 且不在降级映射表：无降级可走，但**必须记账**。降级分支内的记账只覆盖
                            # GPT_FALLBACK_MAP 的 7 个模型；其余（实测 gemini-3.5-flash 无海外授权、
                            # deepseek-v4.1-flash-sg 上游无此 id）此前直接落到错误返回、从不记账，于是
                            # model_list_mode=available 的清单会继续把它标成 available —— 清单里看得见、
                            # 点了就 400（踩雷不记账）。此处只记账，**不**引入静默降级（语义另议）。
                            _mark_model_unavailable(body.get("model") or model_name, uid=curr_uid)
                        if rotator and attempt < max_attempts - 1:
                            failover = _call_failover(rotator, curr_uid, model_name, r.status_code, err_str, attempt=attempt)
                            if failover:
                                curr_uid, curr_headers = failover
                                if on_account_switched:
                                    on_account_switched(curr_uid)
                                await _failover_jitter(rid)
                                continue
                        _record_usage(actual_model, False, t0, error=f"HTTP {r.status_code}",
                                      retry_count=retry_count, retry_reason=retry_reason,
                                      requested_model=requested_model or model_name,
                                      fallback_reason=fallback_reason)
                        yield _err_event(raw, r.status_code)
                        return
                    if on_account_switched and curr_uid:
                        on_account_switched(curr_uid)
                    # 聚合上游流：在聚合与校验完成前保持 Pre-commit 纯净态，不提前 yield 注释心跳，
                    # 确保 DeferredHeaderStreamingResponse 延迟到最终账号确定后才提交响应头，杜绝 failover 响应头错配
                    collected, ttft_ms = await _collect_stream(r, t0)
                    # 空拒答（上游抽样误伤）：本路径是「先聚合后伪流式下发」，
                    # 判定发生在任何字节发往客户端之前 → 无需缓冲窗口，直接同账号重试。
                    if _is_blank_refusal(collected) and blank_retries < _BLANK_REFUSAL_MAX_RETRIES:
                        blank_retries += 1
                        _log(f"{prefix}⚠️ 上游抽样空拒答 (finish={collected['choices'][0].get('finish_reason')}, "
                             f"tokens=0, 正文仅拒答文案)，同账号重试 "
                             f"({blank_retries}/{_BLANK_REFUSAL_MAX_RETRIES})...")
                        collected = None
                        ttft_ms = None
                        await _failover_jitter(rid)
                        continue
        except httpx.HTTPError as e:
            err_payload = getattr(e, "raw", None) or str(e)
            if isinstance(e, UpstreamInBandError) and _is_content_policy_violation(200, err_payload):
                _log(f"{prefix}⚠️ 上游带内内容安全审核拦截 (11140)，不切号直接返回客户端流式错误帧")
                _record_usage(actual_model, False, t0, error="HTTP 400 (11140 content rejected)",
                              retry_count=retry_count, retry_reason=retry_reason,
                              requested_model=requested_model or model_name,
                              fallback_reason=fallback_reason)
                yield _err_event(err_payload.encode("utf-8", "replace"), 400)
                return
            err_status = 200 if isinstance(e, UpstreamInBandError) else 502
            failover_attempted = bool(rotator and attempt < max_attempts - 1)
            if failover_attempted:
                failover = _call_failover(rotator, curr_uid, model_name, err_status, err_payload, attempt=attempt)
                if failover:
                    curr_uid, curr_headers = failover
                    if on_account_switched:
                        on_account_switched(curr_uid)
                    await _failover_jitter(rid)
                    continue
            if isinstance(e, UpstreamInBandError):
                _record_inband_penalty(rotator, curr_uid, model_name, err_payload, failover_attempted)
            _log(f"{prefix}✗ 网络错误 | {model_name} | {e}")
            _record_usage(actual_model, False, t0, error=f"upstream error: {e}",
                          retry_count=retry_count, retry_reason=retry_reason,
                          requested_model=requested_model or model_name,
                          fallback_reason=fallback_reason)
            yield _err_event(str(e).encode(), 502)
            return

        choice = (collected.get("choices") or [{}])[0]
        msg = choice.get("message") or {}
        tool_calls = msg.get("tool_calls") or []

        # 校验 tool_calls 完整性
        valid, reason = _validate_tool_calls(tool_calls)
        if valid or attempt >= max_attempts - 1:
            if not valid:
                _log(f"{prefix}⚠️ tool_calls 校验未通过 ({reason})，已达最大重试次数，尝试原样下发")
                retry_reason = reason
            elif attempt > 0:
                _log(f"{prefix}✅ tool_calls 重试成功修复 (attempt {attempt + 1})")
            break

        retry_count += 1
        retry_reason = reason
        _log(f"{prefix}⚠️ 检测到腾讯后端流式 tool_calls 损坏 ({reason})，自动重试 ({attempt + 1}/{max_attempts})...")
        await asyncio.sleep(0.5)

    if collected is None:
        yield _err_event(b'{"error":{"message":"tool_calls aggregate failed","type":"upstream_error"}}', 502)
        return

    # 伪流式输出：若发生过降级，首包前下发标准 SSE 注释行通知客户端
    if fallback_tried:
        req_m = requested_model or model_name
        yield f": fallback: requested_model={req_m} actual_model={actual_model} reason={fallback_reason or '11102 unauthorized'}\n\n".encode("utf-8")
    if curr_uid:
        _mark_model_available(body.get("model", model_name), uid=curr_uid)  # 运行时学习：记 mapped 正式名
    async for chunk in _pseudo_stream_response(collected, model_name, t0, rid, ttft_ms,
                                              retry_count=retry_count, retry_reason=retry_reason,
                                              actual_model=actual_model, fallback_reason=fallback_reason,
                                              requested_model=requested_model or model_name):
        yield chunk


def _normalize_model_name(name) -> str:
    """空 / 纯空白 / 缺失的模型名归一化为 ``auto``。

    客户端「测试连接」探测常发 ``model: ""``（自定义提供商模型列表为空时），上游对空模型名
    一律返回 400 ``11102 model [] service info not found``。归一化与「缺省即 auto」的既有语义
    一致，让探测拿到真实可用性反馈；非空字符串原样保留（不做 trim，避免改变既有语义）。
    """
    if not isinstance(name, str):
        return "auto"
    return name if name.strip() else "auto"


def _openai_error_body(raw, status: int) -> dict:
    """把上游错误体规范成 OpenAI 形状 ``{"error": {...}}``（不经 FastAPI 的 detail 包裹）。

    非流式路径若 `raise HTTPException(detail=...)`，客户端拿到的是 ``{"detail": ...}``，
    破坏协议形状、也让客户端无法解析错误原因。中文展示文案优先，原始英文 msg 保留在
    ``upstream_message`` 里可追溯。
    """
    raw_bytes = raw if isinstance(raw, (bytes, bytearray)) else str(raw).encode("utf-8", "replace")
    try:
        data = json.loads(raw_bytes.decode("utf-8", "replace"))
    except Exception:
        data = None
    if isinstance(data, dict) and isinstance(data.get("error"), dict):
        return data  # 已是标准形状（含 11140 规范化结果）
    if isinstance(data, dict):
        code = data.get("code")
        msg = data.get("msg") or data.get("message") or ""
        if code is not None and str(code) == "11140":
            return {
                "error": {
                    "message": f"上游内容安全审核未通过 (11140): {msg or '请调整提示词后重试'}",
                    "type": "invalid_request_error",
                    "code": 11140,
                }
            }
        disp = data.get("displayMsg")
        disp_msg = ""
        if isinstance(disp, dict):
            disp_msg = disp.get("zh") or disp.get("zh-hant") or disp.get("en") or ""
        text = str(disp_msg or msg or f"upstream error (HTTP {status})")
        err = {"message": text, "type": "invalid_request_error" if status == 400 else "upstream_error"}
        if code is not None:
            err["code"] = code
        if msg and str(msg) != text:
            err["upstream_message"] = str(msg)
        return {"error": err}
    text = raw_bytes.decode("utf-8", "replace")[:500]
    return {"error": {"message": text or f"upstream error (HTTP {status})", "type": "upstream_error", "code": status}}


def _anthropic_error_type(status: int) -> str:
    """Anthropic 官方错误 type 映射（https://platform.claude.com/docs/en/api/errors）。

    必须按状态给准确类型：客户端 SDK 依赖 error.type 做类型化异常与重试策略
    （429 → rate_limit_error 是可重试信号，误报 api_error 会让客户端错误分类）。
    流式路径 anthropic_stream.py 对 429 已映射为 rate_limit_error，非流式必须一致。
    """
    return {
        400: "invalid_request_error",
        401: "authentication_error",
        402: "billing_error",
        403: "permission_error",
        404: "not_found_error",
        409: "conflict_error",
        413: "request_too_large",
        422: "invalid_request_error",
        429: "rate_limit_error",
        500: "api_error",
        502: "api_error",
        503: "api_error",
        504: "timeout_error",
        529: "overloaded_error",
    }.get(status, "invalid_request_error" if 400 <= status < 500 else "api_error")


def _anthropic_error_body(raw, status: int) -> dict:
    """Anthropic 形状的错误体：``{"type": "error", "error": {...}}``。"""
    inner = _openai_error_body(raw, status)["error"]
    err = {
        "type": _anthropic_error_type(status),
        "message": inner.get("message"),
    }
    if "code" in inner:
        err["code"] = inner["code"]
    return {"type": "error", "error": err}


def _safe_err_raw(raw: bytes, status: int) -> dict:
    try:
        data = json.loads(raw.decode("utf-8", "replace"))
        if isinstance(data, dict):
            code = data.get("code")
            msg = data.get("msg") or data.get("message") or ""
            is_11140 = False
            if code is not None:
                is_11140 = (code == 11140 or str(code) == "11140")
            elif "内容未通过安全审核" in str(msg) or "未通过安全审核" in str(msg) or "request illegal" in str(msg).lower():
                is_11140 = True

            if is_11140:
                return {
                    "error": {
                        "message": f"上游内容安全审核未通过 (11140): {msg or '请调整提示词后重试'}",
                        "type": "invalid_request_error",
                        "code": 11140,
                    }
                }
        return data
    except Exception:
        text = raw.decode("utf-8", "replace")[:500]
        if "11140" in text or "内容未通过安全审核" in text or "request illegal" in text.lower():
            return {
                "error": {
                    "message": "上游内容安全审核未通过 (11140)，请调整提示词后重试",
                    "type": "invalid_request_error",
                    "code": 11140,
                }
            }
        return {"error": {"message": text, "type": "upstream_error", "code": status}}


# ---------------------------------------------------------------------------
# 流式 delta 净化与 reasoning 合并（借鉴 DistPub/workbuddy2api，MIT License）
# strip_empty_delta：剥掉 SSE delta 里的空 content/"" 与空 reasoning_content/""，
#   避免 AI SDK 把空 content 误判为「文本已开始」而产生大量碎片 Thought 块。
# coalesce_reasoning：把零散 reasoning 分片合并为一段，在首个推进对话的 delta
#   （content/tool_calls/finish）之前整段释放，并从 tool_calls 参数流里剥离混入的
#   reasoning，避免工具参数 JSON 被截断/污染。
# 两者均可通过 CONFIG 环境变量关闭（WORKBUDDY_STRIP_EMPTY_DELTA=0 / WORKBUDDY_COALESCE_REASONING=0）。
# ---------------------------------------------------------------------------

_EMPTY_DELTA_KEYS = ("content", "reasoning_content")


def _is_empty_delta_content(value: str) -> bool:
    return value is None or (isinstance(value, str) and value == "")


def _sanitize_delta_obj(obj: Any) -> tuple[bool, Any]:
    """尝试清洗 SSE data JSON；返回 (changed, new_obj)。

    - 若不是 Chat delta 形状（choices/delta 都在），原样返回 (False, obj)
    - 清洗规则：遍历每个 choice.delta
        * 若 content == "" 且 reasoning_content 非空 → 删 content
        * 若 content == "" 且 reasoning_content 也空 → 整个 delta 若仍含
          tool_calls/role 等"非空"字段就保留，但若 delta 完全空（只两个空字段）→ 整 choice 删
        * reasoning_content == "" 同样处理
    """
    if not isinstance(obj, dict):
        return False, obj
    choices = obj.get("choices")
    if not isinstance(choices, list) or not choices:
        return False, obj
    changed = False
    new_choices: list = []
    for ch in choices:
        if not isinstance(ch, dict):
            new_choices.append(ch)
            continue
        delta = ch.get("delta")
        if not isinstance(delta, dict):
            new_choices.append(ch)
            continue

        # 复制 delta 用于清洗
        new_delta = dict(delta)
        delta_changed = False

        for k in _EMPTY_DELTA_KEYS:
            if k not in new_delta:
                continue  # 键不存在≠空串：纯 reasoning delta 没有 content 键，不能因此删帧
            v = new_delta[k]
            if _is_empty_delta_content(v):
                # 仅当存在"非空兄弟字段"时删除这个空字段；
                # 若 delta 里只有这一个空字段，则把整个 choice 也丢掉
                if len(new_delta) == 1:
                    delta = None  # 标记整 choice 删除
                    delta_changed = True
                    break
                if k in new_delta:
                    del new_delta[k]
                    delta_changed = True

        if delta is None:
            # 整个 choice 没有任何有效 delta 字段
            # 但若 choice 仍带 finish_reason（典型收尾 chunk），就保留 finish_reason
            if ch.get("finish_reason"):
                new_choices.append({"index": ch.get("index", 0),
                                    "delta": {},
                                    "finish_reason": ch["finish_reason"]})
                changed = True
            else:
                # 整 choice 丢弃
                changed = True
                continue
        elif delta_changed:
            new_ch = dict(ch)
            new_ch["delta"] = new_delta
            new_choices.append(new_ch)
            changed = True
        else:
            new_choices.append(ch)

    if not changed:
        return False, obj
    new_obj = dict(obj)
    new_obj["choices"] = new_choices
    return True, new_obj


def _sanitize_sse_data(data: str) -> str:
    """清洗单个 SSE data 行（去掉 'data:' 前缀后的 payload）。
    非 JSON / 非 Chat delta 形状 → 原样返回。
    """
    if data == "[DONE]":
        return data
    try:
        obj = json.loads(data)
    except (json.JSONDecodeError, ValueError):
        return data
    changed, new_obj = _sanitize_delta_obj(obj)
    if not changed:
        return data
    # ensure_ascii=False 保留中文，separators 紧凑减少字节
    return json.dumps(new_obj, ensure_ascii=False, separators=(",", ":"))


def _maybe_sanitize_line(line: str) -> str:
    """对单条 SSE 行做"按行"清洗：保留 event:/id:/retry: 等控制行；
    data: 行解析 payload 并清洗后重新拼回 data: 前缀。
    关闭时（CONFIG['strip_empty_delta'] = False）原样返回。
    """
    if not CONFIG.get("strip_empty_delta"):
        return line
    if not line or not line.startswith("data:"):
        return line
    payload = line[5:].lstrip()
    if not payload or payload == "[DONE]":
        return line
    try:
        obj = json.loads(payload)
    except (json.JSONDecodeError, ValueError):
        return line
    _, new_obj = _sanitize_delta_obj(obj)
    if obj is new_obj:
        return line
    return "data: " + json.dumps(new_obj, ensure_ascii=False, separators=(",", ":"))


def _reasoning_text(obj: Any) -> str:
    """从 SSE data JSON 里取第一个 choice.delta 的 reasoning_content（若有）。"""
    try:
        ch = (obj.get("choices") or [{}])[0]
        delta = ch.get("delta") or {}
        r = delta.get("reasoning_content")
        return r if isinstance(r, str) else ""
    except Exception:
        return ""


def _has_non_reasoning_delta(obj: Any) -> bool:
    """该 SSE data 是否携带"会推进对话/工具"的可见内容（content / tool_calls /
    finish_reason / error）。纯 reasoning（或只有 role 收尾）不算。
    """
    if not isinstance(obj, dict):
        return True
    if obj.get("error"):
        return True
    try:
        ch = (obj.get("choices") or [{}])[0]
    except Exception:
        return True
    if not isinstance(ch, dict):
        return True
    delta = ch.get("delta") or {}
    if not isinstance(delta, dict):
        return True
    if ch.get("finish_reason"):
        return True
    # 只要 delta 里出现非空 content / tool_calls，就算"可见推进"
    c = delta.get("content")
    if isinstance(c, str) and c:
        return True
    if delta.get("tool_calls"):
        return True
    if delta.get("refusal"):
        return True
    return False


def _remove_reasoning_from_delta(obj: Any) -> Any:
    """把某个推进 delta 里夹带的 reasoning_content 整段剥掉，返回新对象。

    用于 content 起笔帧或 tool_calls 帧与 reasoning 同帧的情形：推理 token 若混在
    tool_calls 的 arguments 里会让参数 JSON 截断/坏掉；若混在 content 起笔帧里会让
    客户端误判"文本已开始"而提前结束 Thought 周期。剥走后，调用方负责把这段
    reasoning 单独以纯 reasoning delta 释放。无 reasoning 时原样返回同一对象。
    """
    if not isinstance(obj, dict):
        return obj
    choices = obj.get("choices")
    if not isinstance(choices, list) or not choices:
        return obj
    changed = False
    new_choices: list = []
    for ch in choices:
        if not isinstance(ch, dict):
            new_choices.append(ch)
            continue
        delta = ch.get("delta")
        if not isinstance(delta, dict):
            new_choices.append(ch)
            continue
        rc = delta.get("reasoning_content")
        if not isinstance(rc, str) or not rc:
            new_choices.append(ch)
            continue
        new_delta = dict(delta)
        new_delta.pop("reasoning_content", None)
        new_ch = dict(ch)
        new_ch["delta"] = new_delta
        new_choices.append(new_ch)
        changed = True
    if not changed:
        return obj
    new_obj = dict(obj)
    new_obj["choices"] = new_choices
    return new_obj


def _encode_sse_chunk(obj: Any) -> bytes:
    return b"data: " + json.dumps(obj, ensure_ascii=False, separators=(",", ":")).encode("utf-8") + b"\n\n"


def _parse_sse_data_objects(evt: bytes) -> list[Any]:
    """把一个完整 SSE 帧（可能含多行 data:）解析成 payload 对象列表。非 data 行忽略。"""
    out: list[Any] = []
    for ln in evt.split(b"\n"):
        s = ln.lstrip()
        if not s.startswith(b"data:"):
            continue
        payload = s[5:].strip()
        if not payload or payload in (b"[DONE]", b"[done]"):
            out.append(None)  # 占位表示 [DONE]
            continue
        try:
            out.append(json.loads(payload))
        except (json.JSONDecodeError, ValueError):
            # 无法解析的数据行原样透传，不参与合并（交给客户端容错）
            out.append(payload)
    return out


class _ReasoningCoalescer:
    """网关层"流式推理净化与穿插解耦器"：
    1. 纯 reasoning 分片实时流式转发给客户端，杜绝静默积压导致的 60s/140s 超时；
    2. 当 reasoning 与 content 起笔帧或 tool_calls 帧混合时，实时拆解：优先下发
       独立的 reasoning 纯帧，并从推进帧（如工具调用）中剥离混入的 reasoning，
       避免工具参数 JSON 损坏或客户端 Thought 块错乱。
    """

    __slots__ = ()

    def __init__(self) -> None:
        pass

    def _flush_reasoning(self) -> list[bytes]:
        return []

    def feed(self, evt: bytes) -> list[bytes]:
        if not evt:
            return []
        if not CONFIG.get("coalesce_reasoning"):
            # 关闭：原样透传（不重组、不剥离）
            return [evt]

        objs = _parse_sse_data_objects(evt)
        if not objs:
            return [evt]

        merged: list[bytes] = []
        for o in objs:
            if o is None:
                # [DONE]：原样放 [DONE]
                merged.append(b"data: [DONE]\n\n")
                continue
            if not isinstance(o, dict):
                merged.append(evt)
                continue

            rc = _reasoning_text(o)                 # 本 delta 的 reasoning（若有）
            advancing = _has_non_reasoning_delta(o)  # 是否带 content/tool_calls/finish

            # 1. 纯 reasoning（不带推进内容）→ 实时流式下发，杜绝静默阻塞！
            if rc and not advancing:
                merged.append(_encode_sse_chunk(o))
                continue

            # 2. 推进内容到来（content / tool_calls / finish 等）
            if advancing:
                if rc:
                    # 若该推进 delta 自身夹带 reasoning（如与 tool_calls 同帧）：
                    # 先下发纯 reasoning 独立分片，再将 reasoning 从推进帧剥离后下发，
                    # 避免工具 arguments JSON 被思考文本破坏。
                    split_rc = {"choices": [{"index": 0, "delta": {"reasoning_content": rc}}]}
                    merged.append(_encode_sse_chunk(split_rc))
                    o = _remove_reasoning_from_delta(o)
                merged.append(_encode_sse_chunk(o))
                continue

            # 3. 其余（role: "assistant" 等标记帧）原样转发保持帧完整
            merged.append(_encode_sse_chunk(o))
        return merged

    def flush(self) -> list[bytes]:
        return []


class _SseLineBuffer:
    """字节级 SSE 行缓冲解析器。

    上游可能把一行 SSE 拆到多个 TCP chunk 里发（GLM 流经常出现），所以不能
    假设每次 aiter_bytes 拿到的是完整行。每调一次 feed(chunk) 就把内部
    缓冲里能切的完整行（以 \n 分隔）切出来，返回行列表（不含换行符）。
    """

    __slots__ = ("_buf",)

    def __init__(self) -> None:
        self._buf = bytearray()

    def feed(self, chunk: bytes) -> list[bytes]:
        if not chunk:
            return []
        self._buf.extend(chunk)
        out: list[bytes] = []
        while True:
            idx = self._buf.find(b"\n")
            if idx < 0:
                break
            line = bytes(self._buf[:idx])
            del self._buf[:idx + 1]
            if line.endswith(b"\r"):
                line = line[:-1]
            out.append(line)
        return out

    def flush(self) -> list[bytes]:
        if not self._buf:
            return []
        line = bytes(self._buf)
        self._buf.clear()
        if line.endswith(b"\r"):
            line = line[:-1]
        return [line]


def _usage_requested(body: dict) -> bool:
    """判断发往上游的请求是否要求下发末帧 usage（缺省为 True，仅显式 include_usage=False 时为 False）。"""
    if not isinstance(body, dict):
        return True
    opts = body.get("stream_options")
    if not isinstance(opts, dict) or opts.get("include_usage") is None:
        return True
    return bool(opts.get("include_usage"))


def _has_usage_payload(usage: dict | None) -> bool:
    """末帧 usage 是否包含任意有效 token 读数（防空字典 `{}` 误判为已收到 usage）。"""
    if not isinstance(usage, dict) or not usage:
        return False
    return any(
        _usage_int(usage.get(k)) is not None
        for k in ("total_tokens", "prompt_tokens", "completion_tokens")
    )


async def _stream_upstream(url: str, headers: dict, body: dict,
                           model_name: str = "?", t0: float = 0.0, rid: str = "",
                           rotator: Optional[Any] = None, uid: str = "",
                           requested_model: str | None = None,
                           on_account_switched: Optional[Callable[[str], None]] = None):
    """把后端 SSE 原样转发给客户端（后端已是标准 OpenAI SSE，含 tool_calls）。

    同时轻量解析流，统计 finish_reason / tool_calls / usage 用于日志，不阻塞转发。
    完整原始 SSE 累积后落盘到日志（调试用）。
    """
    finish_reason = None
    tool_names: list[str] = []
    usage: dict = {}
    saw_filter = False
    ttft_ms: int | None = None   # 首个含内容 chunk 距 t0 的毫秒数（TTFT）
    err_msg: str | None = None   # 上游错误摘要（None 表示流正常结束）
    buf = b""
    _capture_raw = bool(CONFIG.get("log_payloads"))
    raw_parts: list[bytes] = []  # 仅 --log-payloads 调试时累积；默认关闭，零内存增长
    prefix = f"[{rid}] " if rid else ""
    coal = _ReasoningCoalescer()
    line_buf = _SseLineBuffer()

    inband_err_raw: str | None = None

    def _feed_and_coalesce(chunk: bytes, *, flush: bool = False):
        """字节 chunk → 行缓冲 → 单趟事件解析/统计/清洗 → reasoning 合并 → (转发事件列表)。"""
        nonlocal buf, finish_reason, saw_filter, ttft_ms, attempt_saw_progress, saw_done, saw_tool_calls, inband_err_raw
        for line in line_buf.feed(chunk):
            buf += line + b"\n"
        if flush:
            for line in line_buf.flush():
                buf += line + b"\n"
        # buf 现在累积了完整行；按空行切完整 SSE 事件
        events = []
        while b"\n\n" in buf:
            evt, buf = buf.split(b"\n\n", 1)
            events.append(evt)
        if flush and buf.strip():
            # EOF 残余未带空行收尾时，若是多条 data: 行粘在一起且不含控制头，按行拆出以免 JSON 与 [DONE] 粘连
            lines_rem = [ln for ln in buf.split(b"\n") if ln.strip()]
            has_ctrl = any(ln.lstrip().startswith((b"event:", b"id:", b"retry:")) for ln in lines_rem)
            if has_ctrl:
                events.append(buf.strip(b"\n"))
            else:
                events.extend(lines_rem)
            buf = b""
        out: list[bytes] = []
        strip_empty = CONFIG.get("strip_empty_delta")
        coalesce_rc = CONFIG.get("coalesce_reasoning")

        for evt in events:
            # 1. 纯注释帧/控制行（如 : ping 或 : fallback），直接原样放行，零 JSON 开销
            if evt.startswith(b":"):
                out.append(evt + b"\n\n")
                continue

            cleaned_lines: list[bytes] = []
            any_changed = False

            for ln in evt.split(b"\n"):
                if not ln:
                    continue
                s = ln.lstrip()
                if not s.startswith(b"data:"):
                    cleaned_lines.append(ln)
                    continue

                payload = s[5:].strip()
                if not payload or payload in (b"[DONE]", b"[done]"):
                    saw_done = True          # 上游终止标记：截断哨兵据此判定
                    cleaned_lines.append(b"data: [DONE]")
                    continue

                try:
                    obj = json.loads(payload)
                except Exception:
                    cleaned_lines.append(ln)
                    continue

                err_raw = _extract_sse_error_frame(obj)
                if err_raw is not None:
                    if inband_err_raw is None:
                        inband_err_raw = err_raw
                    any_changed = True
                    break

                # 统计信息单趟就地提取（消灭二次全量 JSON 反序列化）
                if obj.get("usage"):
                    usage.update(obj["usage"])
                for ch in obj.get("choices") or []:
                    if ch.get("finish_reason"):
                        finish_reason = ch["finish_reason"]
                        # 结构化识别审核拦截：上游实测下发下划线 content_filter，
                        # 旧代码只比对连字符 → 真实命中从未被识别（必须归一化）。
                        if _normalize_finish_reason(ch["finish_reason"]) == _FINISH_CONTENT_FILTER:
                            saw_filter = True
                    delta = ch.get("delta") or {}
                    if ttft_ms is None and t0 and delta.get("content"):
                        ttft_ms = int((time.time() - t0) * 1000)
                    # 正文累积：既供空拒答长度阈值判定，也供「是否已越过观察窗」放行
                    if isinstance(delta.get("content"), str) and delta["content"]:
                        attempt_content.append(delta["content"])
                        if not attempt_saw_progress and _progress_reached():
                            attempt_saw_progress = True
                    # reasoning 到达即视为实质推进：空拒答 tokens=0、一个字都不生成，
                    # 真思考流必须逐帧透传，否则 Thought 周期会被整段憋在缓冲里。
                    if _reasoning_text(obj):
                        attempt_saw_progress = True
                    for tc in delta.get("tool_calls") or []:
                        nm = (tc.get("function") or {}).get("name")
                        if nm:
                            tool_names.append(nm)
                    if delta.get("tool_calls"):
                        saw_tool_calls = True
                        attempt_saw_progress = True
                    if not attempt_saw_progress and _progress_reached():
                        attempt_saw_progress = True

                # 空 delta 清洗 + 严格客户端兼容（含 usage 尾帧不得输出 "choices": []）
                cur_changed = False
                cur_obj = obj
                if strip_empty:
                    cur_changed, cur_obj = _sanitize_delta_obj(obj)
                if (
                    isinstance(cur_obj, dict)
                    and isinstance(cur_obj.get("usage"), dict)
                    and cur_obj["usage"]
                    and cur_obj.get("choices") == []
                ):
                    cur_obj = {**cur_obj, "choices": [{"index": 0, "delta": {}}]}
                    cur_changed = True
                if cur_changed:
                    any_changed = True
                    cleaned_lines.append(b"data: " + json.dumps(cur_obj, ensure_ascii=False, separators=(",", ":")).encode("utf-8"))
                else:
                    cleaned_lines.append(ln)

            if inband_err_raw is not None and not cleaned_lines:
                break

            # 事件组装与 reasoning 处理
            cleaned_evt = b"\n".join(cleaned_lines) + b"\n\n" if any_changed else (evt + b"\n\n")
            if not coalesce_rc:
                out.append(cleaned_evt)
            else:
                out += coal.feed(cleaned_evt)
            if inband_err_raw is not None:
                break

        return out

    retry_budget = rotator.get_retry_budget(model_name) if rotator else 1
    max_attempts = retry_budget + 1
    fallback_tried = False
    auth_refresh_tried = False
    fallback_notified = False
    actual_model = body.get("model", model_name)
    fallback_reason = None
    curr_uid = uid
    curr_headers = dict(headers)

    usage_recorded = False
    blank_retries = 0                  # 空拒答同账号重试计数（上限 _BLANK_REFUSAL_MAX_RETRIES）
    pending_events: collections.deque[bytes] = collections.deque()   # 首包确认窗口内缓冲的帧（deque.popleft() 提供 O(1) 冲刷性能）
    attempt_saw_progress = False       # 本轮是否已出现「实质推进」（见 _progress_reached）
    attempt_content: list[str] = []    # 本轮累积正文，供长度阈值与空拒答判定复用
    total_events = 0                   # 本轮收到的成帧事件总数（空流哨兵用）
    saw_done = False                   # 本轮是否收到上游 [DONE] 终止标记（截断哨兵用）
    saw_tool_calls = False             # 本轮是否收到过 tool_calls 分片（缺失末帧 usage 观测用）

    def _progress_reached() -> bool:
        """本轮是否已出现可放行客户端的实质推进。

        空拒答与正常回答在**首个正文帧**上无法区分（拒答文案也走 content delta），
        因此判据不能是「有 content」，而是下面四类确定性信号：
        ① 工具调用；② 非 content_filter 的 finish；③ 非零 token 的 usage；
        ④ 正文累积越过 _BLANK_REFUSAL_MAX_CHARS（真实回答会迅速越过，拒答文案不会）。
        另：reasoning 到达即放行——空拒答的 tokens=0 意味着一个字都没生成，
        真思考流必须逐帧透传，否则会把 Thought 周期整段憋住。
        """
        if attempt_saw_progress:
            return True
        if tool_names:
            return True
        fr = _normalize_finish_reason(finish_reason)
        if fr and fr != _FINISH_CONTENT_FILTER:
            return True
        for v in usage.values():
            iv = _usage_int(v)
            if iv and iv > 0:
                return True
        if sum(len(p) for p in attempt_content) > _BLANK_REFUSAL_MAX_CHARS:
            return True
        return False

    def _pending_refusal_view() -> dict:
        """把首包窗口内的观测还原成聚合结果形状，复用 _is_blank_refusal 判定。"""
        return {
            "choices": [{
                "index": 0,
                "message": {"role": "assistant",
                            "content": "".join(attempt_content) or None,
                            "tool_calls": [{"function": {"name": n}} for n in tool_names] or None},
                "finish_reason": finish_reason,
            }],
            "usage": dict(usage),
        }

    def _reset_attempt_state() -> None:
        """丢弃本轮的缓冲与统计，为新一次尝试腾出干净状态。"""
        nonlocal buf, finish_reason, ttft_ms, err_msg, attempt_saw_progress, saw_filter, total_events, saw_done, saw_tool_calls, line_buf, inband_err_raw
        pending_events.clear()
        attempt_content.clear()
        tool_names.clear()
        usage.clear()
        line_buf = _SseLineBuffer()
        buf = b""
        finish_reason = None
        ttft_ms = None
        err_msg = None
        inband_err_raw = None
        attempt_saw_progress = False
        total_events = 0
        saw_done = False
        saw_tool_calls = False
        # saw_filter 是「本次尝试」的观测：跨尝试残留会污染最终日志标签
        # （重试成功仍显示「内容审核拦截」），必须一并清除。
        saw_filter = False

    def _record_usage_once(*args, **kwargs):
        nonlocal usage_recorded
        if not usage_recorded:
            usage_recorded = True
            # 缓存读数一律在此**单一漏斗**提取，调用点无需各自接线。
            # 本函数有 9 个出口（成功 / 取消 / 内部异常 / 兜底 …），逐点接线必然漏：
            # 上一轮就是这么漏掉整条 _stream_upstream 的（生产台账里同一模型
            # 走流式无 cache 键、走非流式有，而计数式断言给了假安全感）。
            # 在此统一注入，从结构上消除「某条路径静默丢字段」的可能。
            if "cache_read_tokens" not in kwargs:
                _cr, _cw = _usage_cache_counts(usage)
                if _cr is not None:
                    kwargs["cache_read_tokens"] = _cr
                if _cw is not None:
                    kwargs["cache_write_tokens"] = _cw
            _record_usage(*args, **kwargs)

    try:
        for attempt in range(max_attempts):
            url = _resolve_upstream_url(url, curr_headers)
            _ensure_intl_system(body, curr_headers)
            try:
                async with _shared_client_ctx(timeout=_SHARED_TIMEOUT_DEFAULT) as c:
                    async with c.stream("POST", url, headers=curr_headers, json=body) as r:
                        if r.status_code != 200:
                            err = await r.aread()
                            err_str = err.decode("utf-8", "replace")
                            _log(f"{prefix}✗ HTTP {r.status_code} | {model_name} | {_truncate(err_str,200)}")
                            _log(f"{prefix}── ERROR BODY ──\n{err_str}", level="debug")
                            if r.status_code == 401 and not auth_refresh_tried and attempt < max_attempts - 1:
                                auth_refresh_tried = True
                                refreshed_hdrs = await _async_recover_session_on_401(rotator, curr_uid, rid)
                                if refreshed_hdrs:
                                    curr_headers = refreshed_hdrs
                                    _reset_attempt_state()
                                    continue
                            if _is_content_policy_violation(r.status_code, err_str):
                                _log(f"{prefix}⚠️ 上游内容安全审核拦截 (11140)，不切号直接返回客户端流式错误帧")
                                _record_usage_once(actual_model, False, t0, error="HTTP 400 (11140 content rejected)",
                                                   requested_model=requested_model or model_name,
                                                   fallback_reason=fallback_reason)
                                yield _err_event(err, 400)
                                return
                            _record_rate_limit(model_name, err_str, uid=curr_uid, status_code=r.status_code)
                            if not fallback_tried and _is_unauthorized_model_error(r.status_code, err_str) and body.get("model") in GPT_FALLBACK_MAP:
                                fallback_tried = True
                                fb = GPT_FALLBACK_MAP[body["model"]]
                                fallback_reason = "11102 unauthorized"
                                actual_model = fb
                                _mark_model_unavailable(body["model"], uid=curr_uid)  # 运行时学习
                                _record_fallback_event(requested_model or model_name, actual_model, fallback_reason)  # 降级感知
                                req_m = requested_model or model_name
                                _log(f"{prefix}⚠️ 原请求模型 {req_m} (映射: {body['model']}) 上游未授权 (11102)，平滑降级至实际模型 {actual_model} 重试 (原因: {fallback_reason})")
                                body["model"] = fb
                                continue
                            elif _is_unauthorized_model_error(r.status_code, err_str):
                                # 11102 且不在降级映射表：无降级可走，但**必须记账**。降级分支内的记账只覆盖
                                # GPT_FALLBACK_MAP 的 7 个模型；其余（实测 gemini-3.5-flash 无海外授权、
                                # deepseek-v4.1-flash-sg 上游无此 id）此前直接落到错误返回、从不记账，于是
                                # model_list_mode=available 的清单会继续把它标成 available —— 清单里看得见、
                                # 点了就 400（踩雷不记账）。此处只记账，**不**引入静默降级（语义另议）。
                                _mark_model_unavailable(body.get("model") or model_name, uid=curr_uid)
                            if rotator and attempt < max_attempts - 1:
                                failover = _call_failover(rotator, curr_uid, model_name, r.status_code, err_str, attempt=attempt)
                                if failover:
                                    curr_uid, curr_headers = failover
                                    if on_account_switched:
                                        on_account_switched(curr_uid)
                                    await _failover_jitter(rid)
                                    continue
                            _record_usage_once(actual_model, False, t0, error=f"HTTP {r.status_code}",
                                               requested_model=requested_model or model_name,
                                               fallback_reason=fallback_reason)
                            yield _err_event(err, r.status_code)
                            return
                        if on_account_switched and curr_uid:
                            on_account_switched(curr_uid)
                        if fallback_tried and not fallback_notified:
                            fallback_notified = True
                            req_m = requested_model or model_name
                            yield f": fallback: requested_model={req_m} actual_model={actual_model} reason={fallback_reason or '11102 unauthorized'}\n\n".encode("utf-8")
                        byte_iter = r.aiter_bytes()
                        async for chunk in byte_iter:
                            if not chunk:
                                continue
                            if _capture_raw:
                                raw_parts.append(chunk)
                            for evt in _feed_and_coalesce(chunk):
                                total_events += 1
                                # 观察窗：首个实质推进到达前先缓冲，到达后一次性冲刷并按序直通。
                                # 全程无推进（= 空拒答）则一直留在缓冲里，等流结束后判定。
                                if not attempt_saw_progress:
                                    pending_events.append(evt)
                                    continue
                                while pending_events:
                                    yield pending_events.popleft()
                                yield evt
                            if inband_err_raw is not None:
                                break
                        if inband_err_raw is None:
                            for evt in (*_feed_and_coalesce(b"", flush=True), *coal.flush()):
                                total_events += 1
                                if not attempt_saw_progress:
                                    pending_events.append(evt)
                                    continue
                                while pending_events:
                                    yield pending_events.popleft()
                                yield evt
                        if inband_err_raw is not None:
                            if not attempt_saw_progress:
                                pending_events.clear()
                                if _is_content_policy_violation(200, inband_err_raw):
                                    _log(f"{prefix}⚠️ 上游流内内容安全审核拦截 (11140)，不切号直接返回客户端流式错误帧")
                                    _record_usage_once(actual_model, False, t0, error="HTTP 400 (11140 content rejected)",
                                                       requested_model=requested_model or model_name,
                                                       fallback_reason=fallback_reason)
                                    yield _err_event(inband_err_raw.encode("utf-8", "replace"), 400)
                                    return
                                failover_attempted = bool(rotator and attempt < max_attempts - 1)
                                if failover_attempted:
                                    failover = _call_failover(rotator, curr_uid, model_name, 200, inband_err_raw, attempt=attempt)
                                    if failover:
                                        curr_uid, curr_headers = failover
                                        if on_account_switched:
                                            on_account_switched(curr_uid)
                                        _reset_attempt_state()
                                        await _failover_jitter(rid)
                                        continue
                                _record_inband_penalty(rotator, curr_uid, model_name, inband_err_raw, failover_attempted)
                                err_msg = _truncate(inband_err_raw, 200)
                                _record_usage_once(actual_model, False, t0, error=err_msg,
                                                   requested_model=requested_model or model_name,
                                                   fallback_reason=fallback_reason)
                                yield _err_event(
                                    json.dumps(_openai_error_body(inband_err_raw, 502), ensure_ascii=False).encode("utf-8"),
                                    502,
                                )
                                return
                            _record_inband_penalty(rotator, curr_uid, model_name, inband_err_raw, failover_attempted=False)
                            err_msg = _truncate(inband_err_raw, 200)
                            while pending_events:
                                yield pending_events.popleft()
                            yield _err_event(
                                json.dumps(_openai_error_body(inband_err_raw, 502), ensure_ascii=False).encode("utf-8"),
                                502,
                            )
                            break
                        # 空流哨兵：连一个成帧事件都没收到 ⇒ 上游故障，绝不伪装成空回答。
                        # 判据刻意放在观察窗判定**之前**：完全空流与「空拒答」是两回事
                        # （后者有 content_filter + 拒答文案），空流连帧都没有。
                        if total_events == 0:
                            if attempt + 1 < max_attempts:
                                if rotator:
                                    failover = rotator.record_failure_and_failover(
                                        curr_uid, model_name, 502,
                                        "upstream returned an empty stream")
                                    if failover:
                                        curr_uid, curr_headers = failover
                                        if on_account_switched:
                                            on_account_switched(curr_uid)
                                        _log(f"{prefix}⚠️ 上游返回空流（0 帧），换号重试...")
                                        _reset_attempt_state()
                                        await _failover_jitter(rid)
                                        continue
                                _log(f"{prefix}⚠️ 上游返回空流（0 帧），同账号重试...")
                                _reset_attempt_state()
                                await _failover_jitter(rid)
                                continue
                            err_msg = "upstream returned an empty stream"
                            _log(f"{prefix}✗ 上游返回空流（0 帧），已达重试上限")
                            _record_usage_once(actual_model, False, t0, error=err_msg,
                                               requested_model=requested_model or model_name,
                                               fallback_reason=fallback_reason)
                            yield _err_event(json.dumps(
                                {"error": {"message": err_msg, "type": "upstream_error"}}).encode(),
                                502)
                            return
                        # 截断哨兵：上游流被中途切断（既无 [DONE] 也无 finish_reason）。
                        # 判据取「两个终止信号都缺」而非单看其一：上游正常收尾一定给 finish_reason，
                        # 而 finish_reason 之后是否再补 [DONE] 各家实现不一（本机 600 条流式响应实证：
                        # 587/600 只给 finish_reason 不给 [DONE]）——单看 [DONE] 会大面积假红。
                        # 与空流哨兵的层次不同：空流是「一个字都没来」，本判据是「正文来了一部分
                        # 却没有任何收尾标记」，属真正的截断，此时**不得合成正常收尾**，
                        # 必须让客户端看到不完整（否则它把半句话当完整答案消费）。
                        if err_msg is None and not saw_done and finish_reason is None:
                            err_msg = "upstream stream interrupted before completion marker"
                            _log(f"{prefix}✗ 上游流被截断：未收到 [DONE] 或 finish_reason，"
                                 f"已产出 {len(attempt_content)} 段正文")
                            # 先把缓冲里尚未放行的事件交出（保留已产出的诚实内容面），
                            # 再补一个错误帧，客户端据此判定响应不完整。
                            while pending_events:
                                yield pending_events.popleft()
                            yield _err_event(json.dumps(
                                {"error": {"message": err_msg,
                                           "type": "upstream_error"}}).encode(), 502)
                            break
                        # 流已正常结束仍停留在观察窗内 ⇒ 判定是否为空拒答（抽样误伤）
                        if pending_events:
                            if (_is_blank_refusal(_pending_refusal_view())
                                    and blank_retries < _BLANK_REFUSAL_MAX_RETRIES
                                    and attempt + 1 < max_attempts):
                                blank_retries += 1
                                _log(f"{prefix}⚠️ 上游抽样空拒答 (finish={finish_reason}, tokens=0, "
                                     f"正文仅拒答文案)，同账号重试 "
                                     f"({blank_retries}/{_BLANK_REFUSAL_MAX_RETRIES})...")
                                _reset_attempt_state()
                                await _failover_jitter(rid)
                                continue
                            # 非空拒答或已达上限：原样透传，保留诚实的错误面
                            while pending_events:
                                yield pending_events.popleft()
                        break
            except httpx.HTTPError as e:
                err_payload = getattr(e, "raw", None) or str(e)
                # 流式 replay-safety 硬契约：仅在尚未向客户端交付任何实质性输出（not attempt_saw_progress）时允许换号重放；
                # 一旦客户端已经观察到当前 generation 的响应字节，绝对禁止跨账号重放（防内容双重拼接污染），直接终止流并报错。
                if rotator and attempt < max_attempts - 1 and not attempt_saw_progress:
                    failover = _call_failover(rotator, curr_uid, model_name, 502, err_payload, attempt=attempt)
                    if failover:
                        curr_uid, curr_headers = failover
                        if on_account_switched:
                            on_account_switched(curr_uid)
                        _reset_attempt_state()
                        await _failover_jitter(rid)
                        continue
                _log(f"{prefix}✗ 网络错误 | {model_name} | {e}")
                err_msg = f"upstream error: {e}"
                _record_usage_once(actual_model, False, t0, error=err_msg,
                                   requested_model=requested_model or model_name,
                                   fallback_reason=fallback_reason)
                yield _err_event(str(e).encode(), 502)
                return

        # 流正常处理结束输出
        if err_msg is None and curr_uid:
            _mark_model_available(body.get("model", model_name), uid=curr_uid)
            _clear_account_cooldown(curr_uid, model_name, req_start_ms=t0 * 1000)
        elapsed = time.time() - t0 if t0 else 0
        tag = " ⚠️内容审核拦截" if (saw_filter or _normalize_finish_reason(finish_reason) == _FINISH_CONTENT_FILTER) else ""
        req_m = requested_model or model_name
        model_disp = req_m
        if actual_model != req_m:
            model_disp = f"{req_m} (actual: {actual_model}, fallback: {fallback_reason or '11102 unauthorized'})"
        _log(f"{prefix}◀ RESPONSE {model_disp} | {elapsed:.1f}s | stream finish={finish_reason}{tag}"
             + (f" | tool_calls={tool_names}" if tool_names else "")
             + f" | tokens={usage.get('total_tokens', '?')}")
        _log_payload(f"{prefix}── RESPONSE RAW SSE ──\n{b''.join(raw_parts).decode('utf-8','replace')}")
        # 工具调用流缺末帧 usage 观测（借鉴 misakano7545 b749db66）：
        # 客户端拿到半截 tool_calls 参数只能拒跑，状态码与已发字节不动、不惩罚账号，
        # 只把用量记录收敛为异常，让面板能看见真实发生率。
        record_ok = (err_msg is None)
        record_err = err_msg
        if err_msg is None and saw_tool_calls and not _has_usage_payload(usage) and _usage_requested(body):
            record_ok = False
            record_err = "tool_calls stream interrupted before usage"
            _log(f"{prefix}⚠️ 工具调用流在末帧 usage 前结束（finish={finish_reason}，客户端拿到的参数可能半截）")
        _record_usage_once(actual_model, ok=record_ok, t0=t0,
                           input_tokens=usage.get("prompt_tokens"),
                           output_tokens=usage.get("completion_tokens"),
                           ttft_ms=ttft_ms, error=record_err,
                           requested_model=req_m,
                           fallback_reason=fallback_reason)
    except (asyncio.CancelledError, GeneratorExit):
        # 收到结束标记后关流属于正常收尾；此前取消才是客户端提前断开。
        req_m = requested_model or model_name
        completed = err_msg is None and (saw_done or finish_reason is not None)
        _record_usage_once(actual_model, ok=completed, t0=t0,
                           input_tokens=usage.get("prompt_tokens"),
                           output_tokens=usage.get("completion_tokens"),
                           ttft_ms=ttft_ms, error=None if completed else "client disconnected",
                           requested_model=req_m,
                           fallback_reason=fallback_reason)
        raise
    except BaseException as e:
        # 内部流式解析或未预期代码错误，如实记录 stream error，绝不伪装成客户端断开
        req_m = requested_model or model_name
        _record_usage_once(actual_model, ok=False, t0=t0,
                           input_tokens=usage.get("prompt_tokens"),
                           output_tokens=usage.get("completion_tokens"),
                           ttft_ms=ttft_ms, error=f"stream error: {e}",
                           requested_model=req_m,
                           fallback_reason=fallback_reason)
        raise
    finally:
        if uid and uid != curr_uid:
            _release_probe(uid, model_name)
        if curr_uid:
            _release_probe(curr_uid, model_name)
        # 最终安全网：若仍有其他未记录退出的分支，兜底补记一次
        if not usage_recorded:
            req_m = requested_model or model_name
            _record_usage_once(actual_model, ok=False, t0=t0,
                               input_tokens=usage.get("prompt_tokens"),
                               output_tokens=usage.get("completion_tokens"),
                               ttft_ms=ttft_ms, error="stream ended unexpectedly",
                               requested_model=req_m,
                               fallback_reason=fallback_reason)


def _safe_err(r: httpx.Response) -> dict:
    try:
        return {"error": r.json()}
    except Exception:
        return {"error": {"message": r.text[:500], "type": "upstream_error", "code": r.status_code}}


def _err_event(msg: bytes, status: int) -> bytes:
    # 以 OpenAI SSE 错误 chunk 形式返回
    import json as _json
    chunk = _safe_err_raw(msg, status)
    if "error" not in chunk:
        chunk = {"error": chunk}
    return f"data: {_json.dumps(chunk, ensure_ascii=False)}\n\n".encode("utf-8")


# ---------------------------------------------------------------------------
# 启动
# ---------------------------------------------------------------------------

# ---------------------------------------------------------------------------
# 每日签到（手动按钮触发；借鉴 xiaofan6ya/workbuddy2api，MIT License）
#
# 用户拍板（2026-09-08）：不做自动定时签到，GUI 放"签到"按钮手动点击。
# 端点（逆向自 WorkBuddy 桌面端 main/tar.js）：
#   POST /v2/billing/meter/checkin-activity-status —— 活动状态
#   POST /v2/billing/meter/daily-checkin           —— 领取（每日 100 积分）
# 业务码：1001=今日已领 1002=无资格 1003=活动已结束。
# 风控要点：请求经 CredentialManager 注入 X-Device-Token，与桌面端一致。
# ---------------------------------------------------------------------------

_CHECKIN_STATUS_PATH = "/v2/billing/meter/checkin-activity-status"
_CHECKIN_CLAIM_PATH = "/v2/billing/meter/daily-checkin"

_CHECKIN_CODE_MAP = {
    1001: "already_claimed",     # 逆向文档口径
    10001: "already_claimed",    # 实测：已签到时上游返回 HTTP 400 + code 10001
    1002: "not_eligible",
    1003: "event_ended",
}


class _CheckinAuthError(RuntimeError):
    """签到上游拒绝当前账号凭据（HTTP 401）。"""


def _checkin_post(url: str, headers: dict) -> dict:
    """同步 POST 签到端点，返回后端 JSON（失败抛 RuntimeError / _CheckinAuthError）。

    实测：今日已签到时上游返回 HTTP 400 + {"code":10001,"msg":"今天已签到，请明天再来"}。
    该情形是可预期的业务态而非错误，返回错误体交由调用方按 code 归一处理。
    """
    with httpx.Client(timeout=15) as c:
        r = c.post(url, headers=headers, json={})
    if r.status_code == 200:
        return r.json()
    try:
        err_body = r.json()
    except Exception:
        err_body = None
    if isinstance(err_body, dict):
        code = err_body.get("code")
        if code in _CHECKIN_CODE_MAP:
            return err_body  # 业务码错误体（如已签到），交由调用方归一
        msg = str(err_body.get("msg") or err_body.get("message") or "").strip()
        detail = f"HTTP {r.status_code}: {msg}" if msg else f"HTTP {r.status_code}"
    else:
        raw_text = (getattr(r, "text", None) or "").strip()
        if "<html" in raw_text.lower():
            detail = f"HTTP {r.status_code}"
        elif raw_text:
            detail = f"HTTP {r.status_code}: {_truncate(' '.join(raw_text.split()), 120)}"
        else:
            detail = f"HTTP {r.status_code}"
    if r.status_code == 401:
        raise _CheckinAuthError(detail)
    raise RuntimeError(detail)


def _checkin_post_with_retry(cred, path: str) -> dict:
    """发签到请求并在遇上游 HTTP 401 时尝试强制刷新一次凭据后重试。"""
    headers = cred.get_headers()
    try:
        return _checkin_post(_upstream_url(path, headers), headers)
    except _CheckinAuthError as first_err:
        refresh_fn = getattr(cred, "_refresh", None)
        if not callable(refresh_fn):
            raise _CheckinAuthError(
                f"账号授权已失效或被吊销（上游返回 {first_err}），请刷新 Token 或重新网页授权登录"
            ) from first_err
        lock = getattr(cred, "_lock", None)
        try:
            with (lock if lock is not None else nullcontext()):
                refresh_fn()
            new_headers = cred.get_headers()
            return _checkin_post(_upstream_url(path, new_headers), new_headers)
        except _CheckinAuthError as retry_err:
            raise _CheckinAuthError(
                f"账号登录态已失效或被吊销（{retry_err}），请重新网页授权登录"
            ) from retry_err
        except Exception as ref_err:
            raise _CheckinAuthError(
                f"账号登录态已失效，自动刷新失败（{ref_err}），请重新网页授权登录"
            ) from ref_err


def _get_checkin_cred() -> CredentialManager:
    cred = CONFIG.get("cred")
    if cred is not None:
        return cred
    path = find_auth_file()
    if not path:
        raise RuntimeError("未找到登录凭据（请先在桌面端登录）")
    return CredentialManager(path)


@app.get("/api/checkin/status")
async def checkin_status(
    authorization: Optional[str] = Header(default=None),
    x_api_key: Optional[str] = Header(default=None, alias="X-Api-Key"),
):
    """查询签到活动状态（today_checked_in / active / end_time 等）。"""
    _check_auth(authorization, x_api_key)
    def _do_status():
        cred = _get_checkin_cred()
        return _checkin_post_with_retry(cred, _CHECKIN_STATUS_PATH)
    try:
        body = await asyncio.to_thread(_do_status)
    except Exception as e:
        _log(f"✗ 签到状态查询失败: {e}")
        return JSONResponse(
            status_code=503,
            content={"ok": False, "error": str(e), "auth_invalid": isinstance(e, _CheckinAuthError)},
        )
    if body.get("code") not in (0, None):
        return {"ok": False, "error": body.get("msg") or body}
    return {"ok": True, "data": body.get("data") or {}}


_CST_TZ = datetime.timezone(datetime.timedelta(hours=8))


def _now_cst() -> datetime.datetime:
    return datetime.datetime.now(_CST_TZ)


def _is_checkin_activity_closed(st: dict) -> bool:
    """仅当 active 明确为 False 且 end_time 可解析为 CST 过去时刻时判定活动已结束，其余 fail-open。"""
    if not isinstance(st, dict) or st.get("active") is not False:
        return False
    end_raw = str(st.get("end_time") or "").strip()
    if not end_raw:
        return False
    now = _now_cst()
    for fmt in ("%Y-%m-%d %H:%M:%S", "%Y-%m-%d"):
        try:
            dt = datetime.datetime.strptime(end_raw, fmt).replace(tzinfo=_CST_TZ)
        except ValueError:
            continue
        if fmt == "%Y-%m-%d":
            dt = dt + datetime.timedelta(days=1) - datetime.timedelta(seconds=1)
        return now > dt
    return False


@app.post("/api/checkin/claim")
async def checkin_claim(
    authorization: Optional[str] = Header(default=None),
    x_api_key: Optional[str] = Header(default=None, alias="X-Api-Key"),
):
    """执行每日签到领取（GUI 按钮手动触发；成功返回 credit / streak_days）。"""
    _check_auth(authorization, x_api_key)
    def _do_claim():
        cred = _get_checkin_cred()
        # 先查活动状态：今日已签到或活动已明确结束则不再发领取请求（幂等 + 减少无效风控暴露）
        st_body = _checkin_post_with_retry(cred, _CHECKIN_STATUS_PATH)
        st = (st_body.get("data") or {}) if st_body.get("code") in (0, None) else {}
        if st.get("today_checked_in"):
            return "already_claimed", None, st
        if _is_checkin_activity_closed(st):
            return "event_ended", None, st
        return None, _checkin_post_with_retry(cred, _CHECKIN_CLAIM_PATH), st
    try:
        skip_status, body, st = await asyncio.to_thread(_do_claim)
        if skip_status == "already_claimed":
            return {
                "ok": False,
                "status": "already_claimed",
                "msg": "今天已签到，请明天再来",
                "credit": st.get("today_credit") or 0,
                "streak_days": st.get("streak_days") or 0,
                "activity": {"active": st.get("active"), "end_time": st.get("end_time")},
            }
        if skip_status == "event_ended":
            return {
                "ok": False,
                "status": "event_ended",
                "msg": "签到活动已结束",
                "credit": 0,
                "streak_days": st.get("streak_days") or 0,
                "activity": {"active": st.get("active"), "end_time": st.get("end_time")},
            }
    except Exception as e:
        _log(f"✗ 每日签到失败: {e}")
        return JSONResponse(
            status_code=503,
            content={"ok": False, "error": str(e), "auth_invalid": isinstance(e, _CheckinAuthError)},
        )
    code = body.get("code")
    if code and code != 0:
        payload = body.get("data") or {}
        return {
            "ok": False,
            "code": code,
            "status": _CHECKIN_CODE_MAP.get(code, "unknown"),
            "msg": body.get("msg") or "",
            "credit": payload.get("credit") or 0,
            "streak_days": payload.get("streak_days") or 0,
        }
    payload = body.get("data") or {}
    return {
        "ok": True,
        "credit": payload.get("credit") or 0,
        "streak_days": payload.get("streak_days") or 0,
    }


def preflight() -> bool:
    af = find_auth_file()
    sys.stderr.write("==== 预检 ====\n")
    sys.stderr.write(f"平台      : {sys.platform}\n")
    sys.stderr.write(f"Python    : {sys.version.split()[0]}\n")
    sys.stderr.write(f"后端      : {BACKEND} (直连，原生 function calling)\n")
    sys.stderr.write(f"登录文件  : {af or '(未找到 .info，将以 accounts.json 为真源)'}\n")
    if auth_dirs():
        sys.stderr.write(f"已查目录  : {', '.join(str(d) for d in auth_dirs())}\n")
    ok = True
    try:
        # 无 .info 时仍尝试以 accounts.json 为真源读取活跃会话（多账号体系为唯一真源）
        cm = CredentialManager(af)
        info = cm.summary()
        sys.stderr.write(f"账号      : {info.get('nickname')} / {info.get('enterpriseName')}\n")
        sys.stderr.write(f"token过期 : {'是(将自动刷新)' if info['token_expired'] else '否'}\n")
    except Exception as e:
        sys.stderr.write("\n[警告] 未找到可用登录凭据。请在桌面端完成登录（CodeBuddy/WorkBuddy）。\n")
        sys.stderr.write(f"[警告] 读取凭据失败：{e}\n")
        ok = False
    sys.stderr.write("================\n")
    return ok


def _snapshot_settings_from_args(args):
    """快照开关解析（GUI 设置 → CLI → CONFIG 的契约函数）。

    显式 CLI flag 优先；未传时回退环境变量（默认开/留 200，与 CONFIG 初始化一致）。
    返回 (snapshots: bool, keep: int)。
    """
    if getattr(args, "snapshots", None) is not None:
        snap = bool(args.snapshots)
    else:
        snap = _env_compat("SNAPSHOTS", "1").lower() in ("1", "true", "yes")
    raw_keep = getattr(args, "snapshots_keep", None)
    if isinstance(raw_keep, bool) or raw_keep is None:
        keep = _env_int("SNAPSHOTS_KEEP", 200)
    else:
        try:
            keep = max(10, int(raw_keep))
        except (TypeError, ValueError):
            keep = _env_int("SNAPSHOTS_KEEP", 200)
    return snap, keep


def main():
    ap = argparse.ArgumentParser(description="WorkBuddy2API — CodeBuddy/WorkBuddy 转 OpenAI + Anthropic 兼容端点（直连后端）")
    ap.add_argument("--host", default="127.0.0.1")
    ap.add_argument("--port", type=int, default=8787)
    ap.add_argument("--api-key", default=_env_compat("KEY", ""),
                    help="可选：要求客户端携带的 API key（非回环监听时强制要求，回环默认不校验）")
    ap.add_argument("--unsafe-expose", action="store_true",
                    help="当监听非回环地址（如 0.0.0.0）且未设置 --api-key 时，显式确认以无鉴权方式向网络暴露服务（高风险）")
    ap.add_argument("--log", default=None, metavar="PATH",
                    help="开启日志并写到该文件（如 --log converter.log 或 --log /tmp/cb.log）。"
                         "不传则不记日志。")
    ap.add_argument("--log-level", default=_env_compat("LOG_LEVEL", "info"),
                    choices=["info", "debug", "trace"],
                    help="日志详细级别：info（默认，仅记录请求摘要与耗时，不落盘 prompt/response 正文）；"
                         "debug（含错误响应详情）；trace（完整记录请求体与响应流，自动脱敏 Token/Key）。")
    ap.add_argument("--log-payloads", action="store_true",
                    help="在 trace 日志级别下，额外将完整请求体（含 prompt）、响应体及原始 SSE 落盘。"
                         "默认关闭以避免长会话 Prompt 正文写入日志文件。可通过 WORKBUDDY2API_LOG_PAYLOADS=1 开启（兼容旧名 CODEBUDDY2OPENAI_LOG_PAYLOADS）。")
    ap.add_argument("--usage-log", default=None, metavar="PATH",
                    help="开启用量统计：每个聊天请求（流式/非流式）完成后向该文件追加一行 JSONL"
                         "（ts/model/ok/input_tokens/output_tokens/latency_ms/ttft_ms/error/retry_count/retry_reason）。"
                         "不传则不记录。")
    ap.add_argument("--snapshots-log", default=None, metavar="PATH",
                    help="开启请求快照（调试 Tab 数据源）：每个聊天请求完成后追加一条 JSONL"
                         "（端点/模型/状态/耗时/请求体/响应摘要/错误），超 2*keep 行轮转保留 keep 条。"
                         "请求体含完整 prompt 明文（已脱敏 Token/Key）。不传则不记录。")
    ap.add_argument("--snapshots", dest="snapshots", action="store_true", default=None,
                    help="启用请求快照（默认启用；GUI 设置页开关透传此 flag，修改后重启内核生效）。")
    ap.add_argument("--no-snapshots", dest="snapshots", action="store_false",
                    help="禁用请求快照：不再落盘请求体。")
    ap.add_argument("--snapshots-keep", type=int, default=None, metavar="N",
                    help="快照保留条数（默认 200，GUI 设置页透传，修改后重启内核生效）。")
    ap.add_argument("--desensitize", action="store_true",
                    help="启用脱敏：对 system 消息里的合规模板敏感词（DoS/exploit/credential 等）"
                         "插入零宽空格，缓解被后端内容审核误拦。默认关闭。")
    ap.add_argument("--wsl", action="store_true",
                    help="显式开启 WSL 模式：穿透读取 Windows 宿主系统的登录凭据与 accounts.json"
                         "（在 WSL 环境下通常自动检测生效，此开关用于显式开启）。")
    ap.add_argument("--scan-all-users", action="store_true",
                    help="在 WSL 模式下，遍历 /mnt/c/Users 下全部 Windows 用户目录以寻找 CodeBuddy 凭据。"
                         "默认关闭（仅匹配与当前 Linux 用户同名的 Windows 用户），避免多用户机器上的跨用户凭据误读。")
    ap.add_argument("--repair-stream-tools", action="store_true", default=None,
                    help="启用流式 tool_calls 损坏防御（实验性阻塞聚合重试）：针对腾讯后端在流式输出下偶发"
                         " function.name 为空或 arguments 乱码的问题，在请求含 tools 时进行聚合校验与自动重试。"
                         "注意：长思考或大输出模型可能导致首字延迟增加。默认关闭（原生真流式直通）。")
    ap.add_argument("--no-repair-stream-tools", action="store_false", dest="repair_stream_tools",
                    help="禁用流式 tool_calls 损坏防御，强制全量原始 SSE 直通。")
    ap.add_argument("--rotate-mode", choices=["off", "failover", "roundrobin"], default=None,
                    help="多账号凭证调度模式：off (关闭轮换，固定当前活跃账号) / failover (限流自动避让下一个健康账号) / roundrobin (按请求数轮询分摊)。默认 off。")
    ap.add_argument("--rotate-count", type=int, default=None,
                    help="在 roundrobin 模式下，每 N 次请求轮换一次账号。默认 1。")
    ap.add_argument("--model-list-mode", choices=["all", "available"], default=None,
                    help="/v1/models 清单模式：all (全量 + availability 标记) / available (剔除不可用模型)。"
                         "默认热读 settings.json 的 model_list_mode，此处仅作启动兜底。")
    ap.add_argument("--optimize-context", dest="optimize_context", action="store_true", default=None,
                    help="启用 Codex CLI 长上下文最小语义闭包投影压缩（按需剥离模板与折叠早前历史）。默认关闭以保障完整语义。")
    ap.add_argument("--no-optimize-context", dest="optimize_context", action="store_false",
                    help="禁用长上下文投影压缩，保持完整语义。")
    ap.add_argument("--skip-check", action="store_true", help="跳过启动预检")
    args = ap.parse_args()

    # 安全边界校验：非回环地址绑定必须具备访问鉴权
    if not _is_loopback_host(args.host):
        if not args.api_key and not args.unsafe_expose:
            sys.stderr.write(
                f"\n[安全拒绝] 服务绑定至非回环地址 (http://{args.host}:{args.port}) 时，"
                "必须配置 --api-key（或环境变量 WORKBUDDY2API_KEY）进行访问鉴权。\n"
                "若在受信任的隔离网络环境中确实需要无鉴权暴露，请显式指定 --unsafe-expose 启动参数。\n\n"
            )
            sys.exit(1)
        elif not args.api_key and args.unsafe_expose:
            sys.stderr.write(
                f"\n[安全警告] ⚠️ 服务已通过 --unsafe-expose 以无鉴权方式暴露至网络 (http://{args.host}:{args.port})！"
                "网络内任意客户端均可直接消耗您的账号额度。\n\n"
            )

    CONFIG["host"] = args.host
    CONFIG["port"] = args.port
    CONFIG["api_key"] = args.api_key
    CONFIG["unsafe_expose"] = args.unsafe_expose
    CONFIG["desensitize"] = args.desensitize
    CONFIG["wsl"] = args.wsl
    CONFIG["scan_all_users"] = args.scan_all_users or _env_compat("SCAN_ALL_USERS", "").lower() in ("1", "true", "yes")
    if args.repair_stream_tools is not None:
        CONFIG["repair_stream_tools"] = args.repair_stream_tools
    else:
        CONFIG["repair_stream_tools"] = _env_compat("REPAIR_STREAM_TOOLS", "0").lower() in ("1", "true", "yes")
    if args.rotate_mode:
        CONFIG["rotate_mode"] = args.rotate_mode.lower()
    if args.rotate_count is not None:
        CONFIG["rotate_count"] = max(1, args.rotate_count)
    if args.model_list_mode:
        CONFIG["model_list_mode"] = args.model_list_mode.lower()
    if args.optimize_context is not None:
        CONFIG["optimize_context"] = args.optimize_context
    CONFIG["log_path"] = args.log if args.log else _env_compat("LOG", "") or None
    CONFIG["log_level"] = args.log_level
    CONFIG["log_payloads"] = args.log_payloads or _env_compat("LOG_PAYLOADS", "").lower() in ("1", "true", "yes")
    CONFIG["usage_log"] = args.usage_log if args.usage_log else (_env_compat("USAGE_LOG", "") or None)
    CONFIG["snapshots_log"] = args.snapshots_log if args.snapshots_log else (_env_compat("SNAPSHOTS_LOG", "") or None)
    # 快照开关/保留条数：显式 CLI flag（GUI 设置页透传）优先，否则沿用环境变量默认值
    CONFIG["snapshots"], CONFIG["snapshots_keep"] = _snapshot_settings_from_args(args)
    init_cred()

    if not args.skip_check:
        preflight()

    sys.stderr.write(f"\n✅ 监听 http://{args.host}:{args.port}（直连后端，原生 function calling）\n")
    sys.stderr.write("   GET  /v1/models\n")
    sys.stderr.write("   POST /v1/chat/completions   (原生 tools/tool_calls，支持流式)\n")
    sys.stderr.write("   POST /v1/messages           (Anthropic Messages 协议，支持 Claude Code 等)\n")
    sys.stderr.write("   GET  /health\n")
    sys.stderr.write("   GET  /api/usage_summary     (当前账号积分概览，Hermes 配额看板数据源)\n")
    sys.stderr.write("   GET  /api/rate_limit        (上游频率限制 6004 状态与滚动用量，Hermes 配额看板数据源)\n")
    if args.api_key:
        sys.stderr.write("   鉴权已启用（API key 已设置）\n")
    elif not _is_loopback_host(args.host) and args.unsafe_expose:
        sys.stderr.write("   ⚠️ 警告：非回环暴露且无鉴权 (--unsafe-expose)\n")
    if CONFIG["log_path"]:
        payload_flag = "已开启 (--log-payloads)" if CONFIG["log_payloads"] else "已禁用 (需 --log-payloads)"
        sys.stderr.write(f"   日志      : {CONFIG['log_path']} (级别: {CONFIG['log_level']} | Payload 落盘: {payload_flag})\n")
    if args.wsl:
        scan_mode = "全用户扫描 (--scan-all-users)" if CONFIG["scan_all_users"] else "仅当前用户"
        sys.stderr.write(f"   WSL模式   : 已显式启用（穿透宿主 Windows 凭据目录 | {scan_mode}）\n")
    if CONFIG["usage_log"]:
        sys.stderr.write(f"   用量统计  : {CONFIG['usage_log']}\n")
    if args.desensitize:
        sys.stderr.write("   脱敏      : 已启用（system 合规词零宽处理）\n")
    if args.wsl:
        sys.stderr.write("   WSL模式   : 已显式启用（穿透宿主 Windows 凭据目录）\n")
    if CONFIG.get("repair_stream_tools"):
        sys.stderr.write("   工具防御  : 已显式启用（阻塞聚合校验重试模式）\n")
    else:
        sys.stderr.write("   流式管线  : 原生真流式直通（实时下发推理与工具调用）\n")
    sys.stderr.write("按 Ctrl+C 退出。\n\n")

    # 启动时写一条标记
    _log(f"==== converter 启动 ====")

    uvicorn.run(app, host=args.host, port=args.port, log_level="warning")


if __name__ == "__main__":
    main()
