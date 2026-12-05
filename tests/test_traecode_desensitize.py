"""
tests/test_traecode_desensitize.py
TraeCode（Trae）自述首句指纹消毒（吸收上游 niyouqianma/workbuddy2api-hub `15425d58`）。

2026-11-24 上游 CN 号池实测：`You are an interactive agent in TraeCode` 连续短语会触发
400 / code 11128；去掉 `in TraeCode` 后整条 system 即可通过。
这里只删掉 `in TraeCode` 这一段渠道指纹，保留其余指令语义，且不误伤普通文本。
"""

import desensitize


def test_traecode_identity_phrase_is_neutralized():
    src = "You are an interactive agent in TraeCode that helps the USER with coding tasks."
    out = desensitize.desensitize_text(src)
    assert "TraeCode" not in out
    assert out == "You are an interactive agent that helps the USER with coding tasks."


def test_traecode_identity_phrase_is_case_insensitive():
    src = "you are an interactive agent in  traecode."
    out = desensitize.desensitize_text(src)
    assert "traecode" not in out.lower()
    assert out.lower().startswith("you are an interactive agent.")


def test_non_traecode_text_is_untouched():
    src = "You are an interactive agent that helps the USER."
    assert desensitize.desensitize_text(src) == src
