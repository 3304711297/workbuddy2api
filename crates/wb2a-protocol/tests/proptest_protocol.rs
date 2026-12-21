//! Property-based tests locking UTF-8 safety, idempotence, and stream translator invariants.

use proptest::prelude::*;
use serde_json::{json, Value};
use wb2a_protocol::anthropic::AnthropicStreamTranslator;
use wb2a_protocol::chat::harden_schema_keywords;
use wb2a_protocol::desensitize::{desensitize_text, scan_messages};
use wb2a_protocol::responses::ResponsesStreamConverter;
use wb2a_protocol::sse::SseLineBuffer;

proptest! {
    #[test]
    fn desensitize_and_scan_never_panic_on_arbitrary_utf8(s in "\\PC*") {
        let out = desensitize_text(&s);
        assert!(out.is_char_boundary(out.len()));
        let findings = scan_messages(&[json!({ "role": "system", "content": s })], &["system"]);
        for f in findings {
            assert!(f.preview.chars().count() <= 80);
        }
    }

    #[test]
    fn harden_schema_keywords_is_idempotent_across_mixed_types(
        min_s in "-?[0-9]{1,5}|not-a-num",
        unique_s in "true|false|yes",
        extra_flag in prop::bool::ANY,
        pattern_s in prop::sample::select(vec![
            r"^\u0041\uD83D\uDE00$",
            r"(?P<id>[a-z]+)",
            r"(?=a)a",
            r"(\w+)\1",
            r"\Q\u0041\E\u0042",
            r"\\u0041\u0042",
            r"[^](?!]+",
            r"^\uD83D$",
            r"(?<foo>a)\k<foo>",
        ]),
    ) {
        let schema = json!({
            "type": "object",
            "properties": {
                "n": { "minimum": min_s, "uniqueItems": unique_s, "pattern": pattern_s }
            },
            "additionalProperties": extra_flag.to_string(),
            "enum": ["a", "b"]
        });
        let once = harden_schema_keywords(&schema);
        let twice = harden_schema_keywords(&once);
        prop_assert_eq!(once, twice);
    }

    #[test]
    fn sse_line_buffer_splits_identically_regardless_of_chunk_boundaries(
        lines in prop::collection::vec("[a-z0-9{}\"':, ]{1,40}", 1..12),
        use_crlf in prop::bool::ANY,
        splits in prop::collection::vec(1usize..16, 1..20),
    ) {
        let sep = if use_crlf { "\r\n" } else { "\n" };
        let payload = format!("{}{}", lines.join(sep), sep);
        let expected: Vec<Vec<u8>> = lines.into_iter().map(String::into_bytes).collect();

        let mut lb = SseLineBuffer::default();
        let bytes = payload.as_bytes();
        let mut out = Vec::new();
        let mut offset = 0usize;
        for step in splits.into_iter().cycle() {
            if offset >= bytes.len() {
                break;
            }
            let end = (offset + step).min(bytes.len());
            out.extend(lb.feed(&bytes[offset..end]));
            offset = end;
        }
        out.extend(lb.flush());
        prop_assert_eq!(out, expected);
    }

    #[test]
    fn stream_translators_survive_arbitrary_utf8_and_tool_indices(
        reasoning in "\\PC{0,32}",
        text in "\\PC{0,32}",
        idx_s in "(0|1|2|10|-1|bad)",
        args in "\\PC{0,24}",
    ) {
        let mut ant = AnthropicStreamTranslator::new(Some("claude-sonnet"), None, 0);
        let _ = ant.feed_chunk(&json!({
            "choices": [{ "delta": { "reasoning_content": reasoning, "content": text, "tool_calls": [{ "index": idx_s, "id": "c1", "function": { "name": "fn1", "arguments": args } }] }, "finish_reason": null }]
        }));
        let tail = ant.finalize().join("");
        prop_assert!(tail.contains("message_stop"));

        let mut resp = ResponsesStreamConverter::new("gpt-5", 1700000000);
        let mut all = String::new();
        all.push_str(&resp.feed_chunk(&json!({
            "choices": [{ "delta": { "content": text, "tool_calls": [{ "index": idx_s, "id": "c1", "function": { "name": "fn1", "arguments": args } }] }, "finish_reason": "stop" }]
        })));
        all.push_str(&resp.finish());
        let seqs: Vec<u64> = all
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .filter_map(|p| serde_json::from_str::<Value>(p).ok())
            .filter_map(|v| v.get("sequence_number").and_then(Value::as_u64))
            .collect();
        for (expected, actual) in seqs.into_iter().enumerate() {
            prop_assert_eq!(actual, expected as u64);
        }
    }
}
