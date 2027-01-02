//! Stateless protocol compatibility, payload sanitization, and SSE transformers
//! for WorkBuddy2API (OpenAI Chat, Anthropic Messages, OpenAI Responses).

#![forbid(unsafe_code)]

pub mod anthropic;
pub mod chat;
pub mod chat_errors;
pub mod desensitize;
pub mod dsml;
pub mod error;
pub mod pseudo_stream;
pub mod responses;
pub mod schema;
pub mod sse;
pub mod thinking;
pub mod usage;

pub use error::ProtocolError;
