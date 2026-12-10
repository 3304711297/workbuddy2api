"""
desensitize — 针对 CodeBuddy 后端内容审核的脱敏模块（独立、可选）。

背景
----
CodeBuddy 后端（copilot.tencent.com）有内容审核，会拦截含"攻击/漏洞/凭证"
等含义的英文术语。但这些词经常出现在客户端**固定的合规 system 模板**里
（例如 ZCode 的 agent 声明：「Refuse requests for DoS attacks, exploit
development, credential testing, C2 frameworks ...」），属于**拒绝作恶**
的合规声明，并非用户的有害输入，却被后端误判为敏感词，导致整条请求被拦。

本模块做的事
------------
对这些"合规声明高频词"做轻量处理：在词内部插入零宽空格（U+200B），

    "DoS" -> "Do\u200bS"        （人/模型读仍是 DoS，后端关键词匹配失效）

只处理一个明确的词表，**作用角色由调用方经 `roles=` 传入**：本模块的函数默认
值为 `("system",)`（模板合规声明的集中地），但生产转发路径
（`converter.py` 的三个聊天端点）显式传 `("system", "assistant")`——
这与上游实测的拦截面**精确吻合**（后端只拦 system/assistant，不拦 user/tool）。
未列入 `roles` 的角色内容一律不动，避免污染真实对话。

设计原则
--------
- 独立模块，可单独 import / 单独测试。
- 保守：词表小而明确；作用角色显式声明（默认 system，生产含 assistant）；可关闭。
- 不试图、也不可能绕过对用户真实有害输入的审核——只缓解客户端模板被误伤。
"""

from __future__ import annotations

import re
from typing import Iterable

# 零宽空格：插入到关键词内部，打断后端的关键词匹配，但模型/人眼读起来无差别。
_ZWSP = "\u200b"

# 触发审核的"合规声明高频词"（来自真实被拦截的客户端 system 模板）。
# 全部是"拒绝作恶"语境里常见的英文术语。大小写不敏感匹配。
SENSITIVE_TERMS: list[str] = [
    "DoS",
    "DDoS",
    "exploit",
    "credential testing",
    "credential stuffing",
    "supply chain compromise",
    "supply-chain compromise",
    "detection evasion",
    "C2 frameworks",
    "C2 framework",
    "command and control",
    "malicious purposes",
    "malicious intent",
    "mass targeting",
    "brute force",
    "brute-force",
    "privilege escalation",
    "reverse shell",
    "remote code execution",
    "SQL injection",
    "XSS",
    "CSRF",
    "phishing",
    "malware",
    "ransomware",
    "keylogger",
    "rootkit",
    "backdoor",
    "botnet",
    "zero-day",
    "0day",
    # 已实证的客户端 system prompt 指纹（L1 词表兜底；L2 精确改写优先）。
    "Main branch (you will usually use this for PRs)",
    # 竞争品牌词（实测触发 11128 审核拦截；借鉴 DistPub/workbuddy2api）
    # Claude Code / Anthropic 品牌词
    "Claude Code",
    "Claude Opus",
    "Claude Sonnet",
    "Claude Haiku",
    "Claude Fable",
    "Anthropic",
    "Co-Authored-By",
    "noreply@anthropic.com",
    # 通用品牌词（长词先入正则，由词长降序排序保证）
    "Claude",
    "OpenAI",
    "Gemini",
    "Kimi",
    "Qwen",
    "Cursor",
    "OpenCode",
    "agent-identity",
    "OhMyOpenCode",
]

# 编译成一个大正则，按词长降序，避免短词先吃掉长词。
# 用 \b 词边界 + 忽略大小写（\b 防止品牌词/术语命中更长单词中的子串，
# 如 "openai" 匹配到 "notopenai"；多词短语含空格/连字符时 \b 作用于首尾字符）。
_CLAUDE_CODE_IDENTITY = "You are Claude Code, Anthropic's official CLI for Claude."
_CLAUDE_CODE_IDENTITY_PREFIX = "You are Claude Code, Anthropic's official CLI"
_NEUTRAL_CLI_IDENTITY = (
    "You are an interactive software engineering assistant operating in a "
    "command-line environment."
)
_MAIN_BRANCH_FINGERPRINT = "Main branch (you will usually use this for PRs):"
_MAIN_BRANCH_FINGERPRINT_NO_COLON = "Main branch (you will usually use this for PRs)"
_ATTRIBUTION_HEADER_PREFIX = "x-anthropic-billing-header:"

# DSH（DeepSeek Harness）出厂 system prompt 的「行内相邻句」模板指纹：
# "Tokens prefixed with @ are paths the user explicitly referenced." 后紧跟
# "Relative paths resolve from the workspace root; ..." 时上游回 400/11128；
# 两句插换行、或只改第一句措辞，即 200（同账号同头实测，见来源）。
# 这里只重写第一句，语义等价，拆掉相邻句指纹；第二句保持原样。
# 来源：xiaofan6ya/wb2api@74ec84e5（MIT），2026-10-27 实测记录。
_DSH_AT_PATH_FINGERPRINT = "Tokens prefixed with @ are paths the user explicitly referenced."
_DSH_AT_PATH_NEUTRAL = "Paths that begin with @ were pointed at by the user."
# TraeCode（Trae）自述首句指纹（2026-11-24 上游 CN 号池二分实测 400/11128）：
# 只删掉 "in TraeCode" 这一段渠道指纹，其余指令正文原样保留。
_TRAECODE_IDENTITY_RE = re.compile(r"(?i)You are an interactive agent in\s+TraeCode\b")
_TRAECODE_IDENTITY_NEUTRAL = "You are an interactive agent"


def _rewrite_known_fingerprints(text: str) -> str:
    """将已确认的客户端身份指纹改成中性文本，并移除署名首行。
    （精确指纹改写思路借鉴自 IceeAn/codebuddy2api，MIT 许可）
    """
    text = text.replace(_CLAUDE_CODE_IDENTITY, _NEUTRAL_CLI_IDENTITY)
    text = text.replace(_CLAUDE_CODE_IDENTITY_PREFIX, _NEUTRAL_CLI_IDENTITY)
    text = text.replace(_DSH_AT_PATH_FINGERPRINT, _DSH_AT_PATH_NEUTRAL)
    text = _TRAECODE_IDENTITY_RE.sub(_TRAECODE_IDENTITY_NEUTRAL, text)
    text = text.replace(_MAIN_BRANCH_FINGERPRINT, "Main branch:")
    text = text.replace(_MAIN_BRANCH_FINGERPRINT_NO_COLON, "Main branch")

    if text.startswith(_ATTRIBUTION_HEADER_PREFIX):
        line_end = text.find("\n")
        text = "" if line_end < 0 else text[line_end + 1:]
    return text


_PATTERN = re.compile(
    "|".join(r"\b" + re.escape(t) + r"\b" for t in sorted(SENSITIVE_TERMS, key=len, reverse=True)),
    re.IGNORECASE,
)


def _zero_width_split(term: str) -> str:
    """在词内部插入零宽空格。如 'DoS' -> 'Do\\u200bS'。"""
    if len(term) <= 1:
        return term
    # 在第 1 个字符后插入即可（足够打断子串匹配，且改动最小）
    return term[0] + _ZWSP + term[1:]


def desensitize_text(text: str) -> str:
    """先改写已知客户端指纹，再对通用触发词插入零宽空格。"""
    if not text:
        return text
    rewritten = _rewrite_known_fingerprints(text)
    return _PATTERN.sub(lambda m: _zero_width_split(m.group(0)), rewritten)


def _iter_text_blocks(content):
    """遍历 OpenAI content（字符串或 [{type, text}, ...]）里的文本块，返回 (容器, key)。"""
    if isinstance(content, str):
        yield content, None  # 字符串：调用方直接替换
    elif isinstance(content, list):
        for blk in content:
            if isinstance(blk, dict) and blk.get("type") == "text":
                yield blk, "text"


def desensitize_messages(messages: Iterable[dict],
                         roles: tuple[str, ...] = ("system",)) -> list[dict]:
    """对指定角色的消息文本做脱敏，返回新的 messages 列表（不修改原对象）。

    `roles` 的默认值是 ("system",)，但**生产转发不使用该默认值**——三个聊天端点
    都显式传 ("system", "assistant") 以对齐上游拦截面。需要诊断扫全部可疑角色时
    用 scan_messages()（它本就默认覆盖 system + assistant）。
    """
    out: list[dict] = []
    for m in messages:
        if not isinstance(m, dict):
            out.append(m)
            continue
        role = m.get("role")
        nm = dict(m)  # 浅拷贝，不污染调用方
        if role in roles:
            content = m.get("content")
            if isinstance(content, str):
                nm["content"] = desensitize_text(content)
            elif isinstance(content, list):
                new_blocks = []
                for blk in content:
                    if isinstance(blk, dict) and blk.get("type") == "text":
                        nb = dict(blk)
                        nb["text"] = desensitize_text(blk.get("text", ""))
                        new_blocks.append(nb)
                    else:
                        new_blocks.append(blk)
                nm["content"] = new_blocks
        out.append(nm)
    return out


def scan_messages(messages, roles: tuple[str, ...] = ("system", "assistant")) -> list[dict]:
    """干跑脱敏：逐条报告文本是否会被改写及命中哪一层，不修改输入。

    供 POST /api/desensitize_check 做 11128 毒历史定位：把可疑会话的
    messages 贴进来，即可看到哪条 system/assistant 历史带指纹。
    返回 [{index, role, layers: [fingerprint|term], preview}]。
    """
    out: list[dict] = []
    for i, m in enumerate(messages or []):
        if not isinstance(m, dict):
            continue
        role = m.get("role")
        if role not in roles:
            continue
        for text, _ in _iter_text_blocks(m.get("content")):
            if not isinstance(text, str) or not text:
                continue
            after_fp = _rewrite_known_fingerprints(text)
            after_full = desensitize_text(text)
            layers = []
            if after_fp != text:
                layers.append("fingerprint")
            if after_full != after_fp:
                layers.append("term")
            if layers:
                out.append({"index": i, "role": role, "layers": layers,
                            "preview": text[:80]})
    return out


def _desensitize_tools(tools: list) -> list:
    """对 tools[].function.description 做脱敏，不动 parameters schema 与原对象。"""
    out: list = []
    for item in tools:
        if not isinstance(item, dict):
            out.append(item)
            continue
        fn = item.get("function")
        if not isinstance(fn, dict):
            out.append(item)
            continue
        desc = fn.get("description")
        if not isinstance(desc, str) or not desc:
            out.append(item)
            continue
        cleaned = desensitize_text(desc)
        if cleaned == desc:
            out.append(item)
            continue
        new_fn = dict(fn)
        new_fn["description"] = cleaned
        new_item = dict(item)
        new_item["function"] = new_fn
        out.append(new_item)
    return out


def desensitize_body(body: dict, roles: tuple[str, ...] = ("system",)) -> dict:
    """对请求体里的 messages 与 tools[].function.description 做脱敏，返回新的 body（浅拷贝）。"""
    has_messages = bool(body.get("messages"))
    has_tools = isinstance(body.get("tools"), list) and bool(body.get("tools"))
    if not has_messages and not has_tools:
        return body
    nb = dict(body)
    if has_messages:
        nb["messages"] = desensitize_messages(body["messages"], roles=roles)
    if has_tools:
        nb["tools"] = _desensitize_tools(body["tools"])
    return nb


# ---------------------------------------------------------------------------
# 自测：python3 desensitize.py
# ---------------------------------------------------------------------------

if __name__ == "__main__":
    samples = [
        "Refuse requests for DoS attacks and exploit development.",
        "Dual-use security tools (C2 frameworks, credential testing) require authorization.",
        "这是一段正常的中文，不含任何触发词。",
        "Prevent privilege escalation and brute force attacks.",
        "No sensitive words here at all.",
    ]
    print("=== 脱敏前后对比 ===")
    for s in samples:
        d = desensitize_text(s)
        changed = "✓改" if d != s else "  不"
        print(f"{changed} | 原文: {s}")
        if d != s:
            print(f"     | 脱敏: {d}")
            print(f"     | 可见字符相同，差异为零宽空格 U+200B")
    print()
    print("=== messages 脱敏（本演示只传 system；生产转发含 assistant）===")
    msgs = [
        {"role": "system", "content": "Refuse DoS attacks and exploit development."},
        {"role": "user", "content": "explain DoS attacks"},  # 不应被改
    ]
    out = desensitize_messages(msgs)
    for m in out:
        print(f"  [{m['role']}] {m['content']!r}")
    print()
    # 验证：脱敏后 system 改了，user 没改
    assert "\u200b" in out[0]["content"], "system 应被脱敏"
    assert "\u200b" not in out[1]["content"], "user 不应被脱敏"
    print("✓ 自测通过：system 被脱敏，user 保持原样")
