//! Pre-commit SSE header deferral (`DeferredHeaderStreamingResponse`) and protocol stream adapters.

use axum::http::header::{HeaderMap, HeaderName, HeaderValue, CACHE_CONTROL, CONTENT_TYPE};
use bytes::Bytes;
use serde_json::Value;
use std::convert::Infallible;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};
use wb2a_protocol::anthropic::stream::AnthropicStreamTranslator;
use wb2a_protocol::responses::req::{NamespaceToolMap, ResponseHistoryStore};
use wb2a_protocol::responses::stream::ResponsesStreamConverter;

pub enum StreamTransform {
    OpenAiPassthrough,
    Anthropic {
        client_model: String,
        input_tokens: u64,
    },
    Responses {
        mapped_model: String,
        prompt_messages: Vec<Value>,
        history_store: Arc<ResponseHistoryStore>,
        ns_map: NamespaceToolMap,
    },
}

enum AdapterKind {
    Passthrough,
    Anthropic {
        line_buf: String,
        translator: AnthropicStreamTranslator,
    },
    Responses {
        line_buf: String,
        converter: ResponsesStreamConverter,
        prompt_messages: Vec<Value>,
        history_store: Arc<ResponseHistoryStore>,
    },
}

pub fn build_sse_response_headers(active_uid: &str, include_cache_headers: bool) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    if include_cache_headers {
        headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        headers.insert(
            HeaderName::from_static("x-accel-buffering"),
            HeaderValue::from_static("no"),
        );
    }
    if !active_uid.is_empty() {
        if let Ok(hv) = HeaderValue::from_str(active_uid) {
            headers.insert(HeaderName::from_static("x-workbuddy-active-account"), hv);
        }
    }
    headers
}

pub struct StreamSink {
    header_tx: Option<oneshot::Sender<HeaderMap>>,
    chunk_tx: mpsc::Sender<Result<Bytes, Infallible>>,
    latest_uid: String,
    include_cache_headers: bool,
    adapter: AdapterKind,
}

impl StreamSink {
    pub fn new(
        header_tx: oneshot::Sender<HeaderMap>,
        chunk_tx: mpsc::Sender<Result<Bytes, Infallible>>,
        initial_uid: String,
        include_cache_headers: bool,
        transform: StreamTransform,
    ) -> Self {
        let adapter = match transform {
            StreamTransform::OpenAiPassthrough => AdapterKind::Passthrough,
            StreamTransform::Anthropic {
                client_model,
                input_tokens,
            } => AdapterKind::Anthropic {
                line_buf: String::new(),
                translator: AnthropicStreamTranslator::new(
                    Some(&client_model),
                    None,
                    input_tokens,
                ),
            },
            StreamTransform::Responses {
                mapped_model,
                prompt_messages,
                history_store,
                ns_map,
            } => AdapterKind::Responses {
                line_buf: String::new(),
                converter: ResponsesStreamConverter::new(
                    &mapped_model,
                    chrono::Utc::now().timestamp(),
                )
                .with_namespace_map(ns_map),
                prompt_messages,
                history_store,
            },
        };
        Self {
            header_tx: Some(header_tx),
            chunk_tx,
            latest_uid: initial_uid,
            include_cache_headers,
            adapter,
        }
    }

    pub fn set_active_uid(&mut self, uid: &str) {
        if !uid.is_empty() {
            self.latest_uid = uid.to_owned();
        }
    }

    pub async fn closed(&self) {
        self.chunk_tx.closed().await;
    }

    pub fn is_closed(&self) -> bool {
        self.chunk_tx.is_closed()
    }

    fn ensure_committed(&mut self) {
        if let Some(tx) = self.header_tx.take() {
            let hdrs = build_sse_response_headers(&self.latest_uid, self.include_cache_headers);
            let _ = tx.send(hdrs);
        }
    }

    async fn push_bytes(&mut self, data: Bytes) -> bool {
        if data.is_empty() {
            return true;
        }
        self.ensure_committed();
        self.chunk_tx.send(Ok(data)).await.is_ok()
    }

    pub async fn emit(&mut self, raw: Vec<u8>) -> bool {
        if raw.is_empty() {
            return true;
        }
        match &mut self.adapter {
            AdapterKind::Passthrough => self.push_bytes(Bytes::from(raw)).await,
            AdapterKind::Anthropic { .. } | AdapterKind::Responses { .. } => {
                let text = String::from_utf8_lossy(&raw).into_owned();
                let produced = self.translate_lines(&text, false);
                if produced.is_empty() {
                    return true;
                }
                self.push_bytes(Bytes::from(produced.into_bytes())).await
            }
        }
    }

    fn translate_lines(&mut self, text: &str, flush_tail: bool) -> String {
        let mut out = String::new();
        match &mut self.adapter {
            AdapterKind::Passthrough => {}
            AdapterKind::Anthropic {
                line_buf,
                translator,
            } => {
                line_buf.push_str(text);
                while let Some(pos) = line_buf.find('\n') {
                    let line = line_buf[..pos].trim().to_owned();
                    line_buf.drain(..=pos);
                    if line.is_empty() {
                        continue;
                    }
                    if line.starts_with(':') {
                        out.push_str(&line);
                        out.push_str("\n\n");
                    } else {
                        for ev in translator.feed_line(&line) {
                            out.push_str(&ev);
                        }
                    }
                }
                if flush_tail {
                    let tail = line_buf.trim().to_owned();
                    line_buf.clear();
                    if !tail.is_empty() {
                        if tail.starts_with(':') {
                            out.push_str(&tail);
                            out.push_str("\n\n");
                        } else {
                            for ev in translator.feed_line(&tail) {
                                out.push_str(&ev);
                            }
                        }
                    }
                    for ev in translator.finalize() {
                        out.push_str(&ev);
                    }
                }
            }
            AdapterKind::Responses {
                line_buf,
                converter,
                prompt_messages,
                history_store,
            } => {
                line_buf.push_str(text);
                while let Some(pos) = line_buf.find('\n') {
                    let line = line_buf[..pos].trim().to_owned();
                    line_buf.drain(..=pos);
                    if let Some(data_part) = line.strip_prefix("data:").map(str::trim) {
                        if data_part != "[DONE]" {
                            if let Ok(chunk_json) = serde_json::from_str::<Value>(data_part) {
                                let sse = converter.feed_chunk(&chunk_json);
                                if !sse.is_empty() {
                                    out.push_str(&sse);
                                }
                            }
                        }
                    }
                }
                if flush_tail {
                    let tail = line_buf.trim().to_owned();
                    line_buf.clear();
                    if let Some(data_part) = tail.strip_prefix("data:").map(str::trim) {
                        if data_part != "[DONE]" {
                            if let Ok(chunk_json) = serde_json::from_str::<Value>(data_part) {
                                let sse = converter.feed_chunk(&chunk_json);
                                if !sse.is_empty() {
                                    out.push_str(&sse);
                                }
                            }
                        }
                    }
                    let fin = converter.finish();
                    if !fin.is_empty() {
                        out.push_str(&fin);
                    }
                    if !converter.is_failed() && !converter.resp_id.is_empty() {
                        let mut hist = prompt_messages.clone();
                        hist.push(converter.build_assistant_message());
                        history_store.cache(&converter.resp_id, hist);
                    }
                }
            }
        }
        out
    }

    pub async fn finish(&mut self) {
        let final_out = match &self.adapter {
            AdapterKind::Passthrough => String::new(),
            AdapterKind::Anthropic { .. } | AdapterKind::Responses { .. } => {
                self.translate_lines("", true)
            }
        };
        if !final_out.is_empty() {
            let _ = self.push_bytes(Bytes::from(final_out.into_bytes())).await;
        }
        self.ensure_committed();
    }
}

impl Drop for StreamSink {
    fn drop(&mut self) {
        self.ensure_committed();
    }
}
