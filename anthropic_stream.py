"""Anthropic streaming SSE state machine translator.

Translates OpenAI streaming chunk events (data: {"choices": [{"delta": ...}]})
into Anthropic official Messages API SSE stream events:
- message_start
- content_block_start
- content_block_delta
- content_block_stop
- message_delta
- message_stop
"""

from __future__ import annotations

import json
import uuid
from typing import Any, Dict, List, Optional, Union


def _format_sse(event: str, data: dict) -> str:
    """Format an event name and dict payload into standard SSE format."""
    return f"event: {event}\ndata: {json.dumps(data, ensure_ascii=False)}\n\n"


_NON_TERMINAL_FINISH_REASONS = frozenset({
    "", "null", "none", "nil", "undefined", "false", "0", "in_progress", "generating"
})


def _tool_index(value: Any) -> int:
    """把上游 tool_call 的 `index` 归一为 int（字符串/缺失/负数一律容错）。

    ⚠️ 本模块用 index 同时做 `self._known_tools` / `self._tool_blocks` 的键。上游若用
    字符串下发（`"0"`）或混用类型，就会与 int 键分裂成两个槽位：同一个工具调用被拆成
    两个 content_block_start、`tool_use` 块重复且 args 各持一半，客户端报「tool_use id
    重复」。归一后再当键，可消除这一整类分裂。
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


def _is_terminal_finish_reason(reason: Any) -> bool:
    """Determine whether a finish_reason indicates actual stream completion.

    Filters out empty strings, whitespace, JSON-serialized null/none strings,
    and transient progress indicators that must not cut content blocks prematurely.
    """
    if not reason:
        return False
    if not isinstance(reason, (str, bytes)):
        return False
    val = reason.decode("utf-8", "replace") if isinstance(reason, bytes) else str(reason)
    return val.strip().lower() not in _NON_TERMINAL_FINISH_REASONS


class AnthropicStreamTranslator:
    """State machine translator for converting OpenAI chunk streams to Anthropic SSE events.

    Tracks transitions between reasoning/thinking blocks, text blocks, and tool_use blocks,
    maintaining strict block indexing and proper Anthropic event lifecycle.
    """

    def __init__(
        self,
        model: Optional[str] = None,
        message_id: Optional[str] = None,
        input_tokens: int = 0,
    ) -> None:
        self.model: str = model or "claude-3-5-sonnet-20241022"
        self._model_explicit: bool = bool(model)

        raw_id = message_id or f"msg_{uuid.uuid4().hex}"
        if raw_id.startswith("chatcmpl-"):
            self.message_id = f"msg_{raw_id[9:]}"
        elif not raw_id.startswith("msg_"):
            self.message_id = f"msg_{raw_id}"
        else:
            self.message_id = raw_id

        self.input_tokens: int = input_tokens
        self.output_tokens: int = 0
        self._last_raw_usage: Optional[dict] = None
        self._estimated_tokens: int = 0

        self.current_block_index: int = 0
        self.active_block_type: Optional[str] = None  # "thinking" | "text" | "tool_use"
        self.active_tool_index: Optional[int] = None
        self.active_tool_id: Optional[str] = None
        self.active_tool_name: Optional[str] = None
        self._thinking_sealed: bool = False
        self._known_tools: Dict[int, Dict[str, Any]] = {}
        self._tool_blocks: Dict[int, Dict[str, Any]] = {}

        self._message_start_emitted: bool = False
        self._message_delta_emitted: bool = False
        self._message_stop_emitted: bool = False
        self._finish_reason: Optional[str] = None
        self._had_tool_call: bool = False
        self._finished: bool = False

    def _make_message_start(self) -> str:
        self._message_start_emitted = True
        return _format_sse(
            "message_start",
            {
                "type": "message_start",
                "message": {
                    "id": self.message_id,
                    "type": "message",
                    "role": "assistant",
                    "content": [],
                    "model": self.model,
                    "stop_reason": None,
                    "stop_sequence": None,
                    "usage": {
                        "input_tokens": self.input_tokens,
                        "output_tokens": 1,
                    },
                },
            },
        )

    def _map_finish_reason(self, reason: Optional[str]) -> str:
        if self._had_tool_call:
            return "tool_use"
        if not reason or not isinstance(reason, (str, bytes)):
            return "end_turn"
        r = (reason.decode("utf-8", "replace") if isinstance(reason, bytes) else str(reason)).strip().lower()
        if r in ("stop", "eos", "done", "complete"):
            return "end_turn"
        if r in ("tool_calls", "function_call"):
            return "tool_use"
        if r in ("length", "max_tokens"):
            return "max_tokens"
        if r in ("content_filter", "sensitive", "safety"):
            return "stop_sequence"
        return "end_turn"

    def _update_usage(self, raw_usage: dict) -> None:
        if isinstance(raw_usage, dict):
            self._last_raw_usage = raw_usage
            if "completion_tokens" in raw_usage and raw_usage["completion_tokens"] is not None:
                self.output_tokens = int(raw_usage["completion_tokens"])
            elif "output_tokens" in raw_usage and raw_usage["output_tokens"] is not None:
                self.output_tokens = int(raw_usage["output_tokens"])
            if "prompt_tokens" in raw_usage and raw_usage["prompt_tokens"] is not None:
                self.input_tokens = int(raw_usage["prompt_tokens"])
            elif "input_tokens" in raw_usage and raw_usage["input_tokens"] is not None:
                self.input_tokens = int(raw_usage["input_tokens"])

    def _build_delta_usage(self, tokens_out: int) -> dict:
        from anthropic_compat import translate_usage_to_anthropic
        raw = getattr(self, "_last_raw_usage", None)
        if isinstance(raw, dict) and raw:
            return translate_usage_to_anthropic(raw, output_tokens_override=tokens_out)
        return {
            "input_tokens": int(self.input_tokens or 0),
            "output_tokens": tokens_out,
        }

    def _close_all_tool_blocks(self) -> List[str]:
        events: List[str] = []
        for tc_idx in sorted(self._tool_blocks.keys()):
            block = self._tool_blocks[tc_idx]
            if not block.get("closed"):
                block["closed"] = True
                events.append(
                    _format_sse(
                        "content_block_stop",
                        {
                            "type": "content_block_stop",
                            "index": block["index"],
                        },
                    )
                )
        if self.active_block_type == "tool_use":
            self.active_block_type = None
            self.active_tool_index = None
            self.active_tool_id = None
            self.active_tool_name = None
        return events

    def _close_active_block(self) -> List[str]:
        if self.active_block_type == "tool_use":
            return self._close_all_tool_blocks()
        events: List[str] = []
        if self.active_block_type is not None:
            if self.active_block_type == "thinking":
                self._thinking_sealed = True
            events.append(
                _format_sse(
                    "content_block_stop",
                    {
                        "type": "content_block_stop",
                        "index": self.current_block_index,
                    },
                )
            )
            self.current_block_index += 1
            self.active_block_type = None
            self.active_tool_index = None
            self.active_tool_id = None
            self.active_tool_name = None
        return events

    def feed_chunk(self, chunk: dict) -> List[str]:
        """Process an already parsed OpenAI chunk dictionary and return Anthropic SSE events."""
        if self._finished:
            return []

        # 处理上游错误 chunk（由 _err_event 发出）
        if "error" in chunk and isinstance(chunk["error"], dict):
            err_data = chunk["error"]
            err_type = "invalid_request_error"
            code = err_data.get("code")
            if code in (429, "429"):
                err_type = "rate_limit_error"
            elif code in (500, 502, 503, "500", "502", "503"):
                err_type = "api_error"
            self._finished = True
            return [
                _format_sse(
                    "error",
                    {
                        "type": "error",
                        "error": {
                            "type": err_type,
                            "message": str(err_data.get("message") or "upstream error"),
                        },
                    },
                )
            ]

        events: List[str] = []

        # Update model if not explicitly specified at init
        if not self._model_explicit and chunk.get("model"):
            self.model = chunk["model"]

        # Update message_id from chunk if still default/empty and not emitted yet
        if chunk.get("id") and not self._message_start_emitted:
            raw_id = str(chunk["id"])
            if raw_id.startswith("chatcmpl-"):
                self.message_id = f"msg_{raw_id[9:]}"
            elif not raw_id.startswith("msg_"):
                self.message_id = f"msg_{raw_id}"
            else:
                self.message_id = raw_id

        # Update usage if available
        if "usage" in chunk and isinstance(chunk["usage"], dict) and chunk["usage"]:
            self._update_usage(chunk["usage"])

        choices = chunk.get("choices", [])
        if not choices:
            return events

        # Emit message_start prior to any content processing
        if not self._message_start_emitted:
            events.append(self._make_message_start())

        choice = choices[0]
        delta = choice.get("delta", {})
        finish_reason = choice.get("finish_reason")

        # 1. Reasoning / thinking content
        reasoning = delta.get("reasoning_content") or delta.get("reasoning")
        if reasoning:
            self._estimated_tokens += max(1, len(reasoning) // 4)
            if not self._thinking_sealed:
                if self.active_block_type != "thinking":
                    events.extend(self._close_active_block())
                    self.active_block_type = "thinking"
                    events.append(
                        _format_sse(
                            "content_block_start",
                            {
                                "type": "content_block_start",
                                "index": self.current_block_index,
                                "content_block": {
                                    "type": "thinking",
                                    "thinking": "",
                                },
                            },
                        )
                    )
                events.append(
                    _format_sse(
                        "content_block_delta",
                        {
                            "type": "content_block_delta",
                            "index": self.current_block_index,
                            "delta": {
                                "type": "thinking_delta",
                                "thinking": reasoning,
                            },
                        },
                    )
                )

        # 2. Text content
        content = delta.get("content")
        if content:
            self._thinking_sealed = True
            self._estimated_tokens += max(1, len(content) // 4)
            if self.active_block_type != "text":
                events.extend(self._close_active_block())
                self.active_block_type = "text"
                events.append(
                    _format_sse(
                        "content_block_start",
                        {
                            "type": "content_block_start",
                            "index": self.current_block_index,
                            "content_block": {
                                "type": "text",
                                "text": "",
                            },
                        },
                    )
                )
            events.append(
                _format_sse(
                    "content_block_delta",
                    {
                        "type": "content_block_delta",
                        "index": self.current_block_index,
                        "delta": {
                            "type": "text_delta",
                            "text": content,
                        },
                    },
                )
            )

        # 3. Tool calls
        tool_calls = delta.get("tool_calls")
        if tool_calls:
            self._thinking_sealed = True
            self._had_tool_call = True
            # If thinking or text was active, close it
            if self.active_block_type in ("thinking", "text"):
                events.extend(self._close_active_block())
            self.active_block_type = "tool_use"

            from converter import _resolve_tool_slot_key
            for tc in tool_calls:
                tc_idx = _resolve_tool_slot_key(self._known_tools, tc)
                fn = tc.get("function") or {}

                meta = self._known_tools.setdefault(tc_idx, {})
                if tc.get("id") and not meta.get("id"):
                    meta["id"] = tc["id"]
                if fn.get("name") and not meta.get("name"):
                    meta["name"] = fn["name"]

                block = self._tool_blocks.get(tc_idx)
                if block is None:
                    # 首次遇到该工具：分配 Anthropic block index 并发射 content_block_start
                    tool_id = meta.get("id") or tc.get("id") or f"call_{uuid.uuid4().hex[:8]}"
                    tool_name = meta.get("name") or fn.get("name", "")
                    block = {
                        "index": self.current_block_index,
                        "id": tool_id,
                        "name": tool_name,
                        "closed": False,
                    }
                    self._tool_blocks[tc_idx] = block
                    self.active_tool_index = tc_idx
                    self.active_tool_id = tool_id
                    self.active_tool_name = tool_name
                    self.current_block_index += 1

                    events.append(
                        _format_sse(
                            "content_block_start",
                            {
                                "type": "content_block_start",
                                "index": block["index"],
                                "content_block": {
                                    "type": "tool_use",
                                    "id": block["id"],
                                    "name": block["name"],
                                    "input": {},
                                },
                            },
                        )
                    )
                else:
                    if tc.get("id") and not block.get("id"):
                        block["id"] = tc["id"]
                    if fn.get("name") and not block.get("name"):
                        block["name"] = fn["name"]

                args_delta = fn.get("arguments")
                if args_delta:
                    self._estimated_tokens += max(1, len(args_delta) // 4)
                    events.append(
                        _format_sse(
                            "content_block_delta",
                            {
                                "type": "content_block_delta",
                                "index": block["index"],
                                "delta": {
                                    "type": "input_json_delta",
                                    "partial_json": args_delta,
                                },
                            },
                        )
                    )

        # 4. Finish reason
        if _is_terminal_finish_reason(finish_reason):
            self._finish_reason = str(finish_reason).strip()
            events.extend(self._close_active_block())
            events.extend(self._close_all_tool_blocks())

            if not self._message_delta_emitted:
                stop_reason = self._map_finish_reason(finish_reason)
                tokens_out = self.output_tokens if self.output_tokens > 0 else max(1, self._estimated_tokens)
                events.append(
                    _format_sse(
                        "message_delta",
                        {
                            "type": "message_delta",
                            "delta": {
                                "stop_reason": stop_reason,
                                "stop_sequence": None,
                            },
                            "usage": self._build_delta_usage(tokens_out),
                        },
                    )
                )
                self._message_delta_emitted = True

        return events

    def feed_line(self, line: str) -> List[str]:
        """Process a raw SSE text line (e.g. 'data: {...}' or 'data: [DONE]')."""
        line = line.strip()
        if not line:
            return []
        if line.startswith(":"):
            return []
        if line.startswith("data:"):
            payload = line[5:].strip()
        else:
            payload = line

        if payload == "[DONE]":
            return self.finalize()

        try:
            chunk = json.loads(payload)
        except json.JSONDecodeError:
            return []

        return self.feed_chunk(chunk)

    def feed(self, item: Union[str, dict]) -> List[str]:
        """Convenience feed method accepting either raw line string or chunk dictionary."""
        if isinstance(item, dict):
            return self.feed_chunk(item)
        if isinstance(item, str):
            return self.feed_line(item)
        return []

    def finalize(self) -> List[str]:
        """Close any unclosed blocks and emit message_delta / message_stop if not emitted."""
        if self._finished:
            return []

        events: List[str] = []
        if not self._message_start_emitted:
            events.append(self._make_message_start())

        # Close any active block
        events.extend(self._close_active_block())
        events.extend(self._close_all_tool_blocks())

        # Emit message_delta if not yet emitted
        if not self._message_delta_emitted:
            stop_reason = self._map_finish_reason(self._finish_reason)
            tokens_out = self.output_tokens if self.output_tokens > 0 else max(1, self._estimated_tokens)
            events.append(
                _format_sse(
                    "message_delta",
                    {
                        "type": "message_delta",
                        "delta": {
                            "stop_reason": stop_reason,
                            "stop_sequence": None,
                        },
                        "usage": self._build_delta_usage(tokens_out),
                    },
                )
            )
            self._message_delta_emitted = True

        # Emit message_stop if not yet emitted
        if not self._message_stop_emitted:
            events.append(
                _format_sse(
                    "message_stop",
                    {
                        "type": "message_stop",
                    },
                )
            )
            self._message_stop_emitted = True

        self._finished = True
        return events
